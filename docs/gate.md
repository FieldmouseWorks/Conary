# Stateless PR Merge Gate

`cn gate` evaluates whether a GitHub pull request may merge onto trunk using
only GitHub's REST API, trusted policy on the default branch, and attested
exact-tree evidence—with no daemon, no local ledger, and no anchor repository.

## Verdicts and exit codes

| Verdict | Exit code | Meaning |
|---|---|---|
| `allow-auto` | `0` | `R0`/`R1` (not `review`-raised) with valid exact-tree attested positive CI and negative-run evidence; eligible to merge automatically without human approval. |
| `allow-approved` | `0` | `R2` or `review`-raised with all required exact-tree evidence, required candidate-bound `conary service v1` judgment (for `R2`), and an authorized non-author human approval bound to the exact candidate head and live trunk. |
| `needs-human` | `65` | `R2` or `review`-raised change whose automated checks, attestations, and judgments are clean, waiting on an authorized non-author human approval bound to head and live trunk. |
| `blocked` | `65` | Missing/invalid exact-tree attested evidence, missing required judgment, failing or pending checks/statuses, unmergeable or stale candidate tree, closed PR, or non-trunk base. |

Exit `75` means GitHub was unavailable (transient error); exit `2` means
invalid CLI arguments.

## Security invariants

- **Policy from live trunk only.** `--repo-dir` reads
  `origin/<default-branch>:.conary/policy.json` from git objects without
  executing candidate files, and `cn gate` refuses evaluation if that commit
  does not match the live trunk SHA returned by GitHub. `ALWAYS_R2`
  (`AGENTS.md`, `CLAUDE.md`, `.github/`, `.conary/`, `CODEOWNERS`) is enforced
  in code and cannot be lowered by policy.
- **Candidate-diff classification.** Policy classifies both the PR's
  `base..head` diff and the live `trunk..candidate` merge diff, retaining the
  higher risk class (catching protected paths introduced by trunk renames).
- **Monotonic label raises.** `r2` and `review` labels are read from immutable
  PR timeline events and can only raise requirements; removing a label never
  lowers risk class.
- **Exact-tree & trunk binding.** Positive CI and negative-run attestations
  must verify cryptographically (GitHub OIDC against a trusted default-branch
  signer workflow on a fresh runner, or a trusted `conary service v1` Ed25519
  key) and bind the exact candidate tree (and exact live trunk merge parent for
  `R2`).
- **Authorized human approvals.** For `R2` and `review`-raised PRs, approvals
  must come from a configured `--approver LOGIN:ID` account other than the PR
  author, must not be superseded by a later or undated revocation, and must
  explicitly bind the candidate head and live trunk.
- **Final live revalidation.** After verifying attestations, `cn gate`
  re-reads live PR state, trunk, timeline raises, reviews, check runs, and
  commit statuses before issuing an allow verdict.

## CLI usage

```sh
cn gate owner/repo 42 \
  --head "$HEAD_SHA" \
  --repo-dir .conary-default \
  --default-branch main \
  --signer-workflow FieldmouseWorks/Conary/.github/workflows/attest.yml \
  --approver "alice:12345" \
  --ignore-status conary/gate \
  --markdown-out "$RUNNER_TEMP/gate.md"
```

Pass `--policy FILE` for an external policy file, `--default-policy` to
explicitly opt into `{}` (with `ALWAYS_R2`), `--judgment-check CHECK` and
`--producer-keys FILE` for `R2` service judgments, and `--markdown` or
`--human` for human-readable output.

## Reusable GitHub Actions workflow (`.github/workflows/conary-gate.yml`)

Repositories can enforce the gate without running any server by calling
[`.github/workflows/conary-gate.yml`](../.github/workflows/conary-gate.yml)
pinned to a commit SHA on `FieldmouseWorks/Conary`'s default branch.

The reusable workflow never checks out or executes untrusted PR head code: it
checks out only the repository's default branch for `.conary/policy.json`,
installs `cn` from a SHA-256-verified release (or a pinned default-branch
commit of `FieldmouseWorks/Conary`), runs `cn gate`, publishes the
`conary/gate` commit status, and optionally upserts a single
`<!-- conary-gate -->` PR summary comment.

Trigger the caller workflow **strictly from default-branch events** so a PR
cannot modify the gate workflow that judges it:

- `workflow_run` after your CI attestation workflow completes, and after a
  zero-privilege `pull_request_review` bridge workflow (`submitted`, `edited`,
  `dismissed`) completes (never run a privileged gate directly on
  `pull_request_review`, which GitHub executes from the PR merge ref)
- `pull_request_target` on `opened`, `synchronize`, `edited`, `labeled`,
  `unlabeled`, and `reopened` events (without ever checking out PR head code),
  ensuring shared-head conflicts and label raises are evaluated immediately
- `push` to the default branch (re-evaluating open PRs so stale green statuses
  are invalidated when trunk advances)
- `workflow_dispatch` restricted to `refs/heads/<default-branch>`

Pull requests that modify `.github/` are classified `ALWAYS_R2` and
intentionally cannot self-attest via PR CI workflows (`trusted_caller` in
[docs/ci-attestation.md](ci-attestation.md)); they require either a trusted
`conary service v1` producer (configured via repository variables
`CONARY_POSITIVE_CHECKS` and `CONARY_JUDGMENT_CHECKS` plus secret
`CONARY_PRODUCER_KEYS_JSON`, alongside `CONARY_APPROVERS`) or owner-authorized
landing after review.

If multiple open PRs targeting the default branch share the exact same head
commit SHA, `conary-gate.yml` fails closed on the shared `conary/gate` commit
status so a lower-risk PR can never overwrite a higher-risk PR's required
approval or block.

## Exact-tree autonomous landing (`.github/workflows/conary-land.yml`)

`conary-gate.yml` intentionally stays read-only on git contents
(`contents: read`) and emits `landable-targets`: the exact
`{pr, head, trunk, candidate_tree, verdict, class, status_id}` entries that
passed both `cn gate` and the live exclusive-PR ownership check.

Repositories that want `R0`/`R1` PRs (and optionally `allow-approved` `R2`
PRs) to land automatically call
[`.github/workflows/conary-land.yml`](../.github/workflows/conary-land.yml) in
a downstream job gated on `vars.CONARY_AUTO_MERGE == 'true'`:

- **Privilege separation & zero candidate checkout.** `conary-land.yml` never
  checks out PR code (only the default branch for `.conary/policy.json`,
  verified against live trunk by `cn gate`), refuses to run off
  `refs/heads/<default-branch>`, and serializes landings per repository default
  branch via job-level concurrency (`cancel-in-progress: false`).
- **Server-side strict up-to-date enforcement.** Before merging any PR,
  `conary-land.yml` affirmatively verifies an active GitHub Branch Ruleset on
  the default branch with `strict_required_status_checks_policy: true`
  requiring `conary/gate` (case-insensitive) **and**
  `current_user_can_bypass == "never"` for the landing token (failing closed on
  missing ruleset read permission, API errors, classic-only protection, or
  bypass-capable tokens), and requires the PR branch to have `behind_by == 0`
  and `.base.sha == <trunk>` relative to the exact evaluated `trunk`. Because
  GitHub enforces strict up-to-date ruleset checks on `PUT /pulls/{pr}/merge`
  (while the REST `sha` parameter pins the PR head), any concurrent trunk move
  makes the PR out of date so GitHub rejects the merge rather than landing an
  untested merge on a newer trunk.
- **Live `cn gate` re-verification before landing.** Immediately before calling
  `PUT /repos/{owner}/{repo}/pulls/{pr}/merge` with `sha=<head>`,
  `conary-land.yml` re-checks that:
  1. `git/ref/heads/<default-branch>` still matches the exact evaluated `trunk`
     SHA and `compare/<trunk>...<head>` has `behind_by == 0`;
  2. the PR is still the exclusive open PR targeting the default branch at
     `head`;
  3. the latest `conary/gate` commit status (case-insensitive context) still
     has the **exact** `status_id`, `state == "success"`, and
     `description == "<class>: <verdict>"` published by `conary-gate.yml` (so a
     superseded status can never bypass `allow-approved` opt-in or hide a newer
     block);
  4. a fresh, live `cn gate` invocation against `--head <head>` and live trunk
     re-verifies all cryptographic attestations, check runs (`filter=all`),
     commit statuses, PR timeline events, reviews, draft status, and policy
     with zero pre-snapshot ABA window, and returns the exact expected
     `verdict`, `class`, `head`, `trunk`, and `candidate_tree`;
  5. `allow-auto` never lands an `R2` target, and `allow-approved` lands only
     when `allow-approved: true` (`CONARY_AUTO_MERGE_APPROVED=true`).
- **GitHub Merge Queue status.** `conary-land.yml` intentionally fails closed
  if a GitHub Merge Queue is active on the default branch because `conary/gate`
  does not yet evaluate combined `merge_group` commits.
- **Landing token & concurrency.** GitHub suppresses downstream
  `push`-triggered workflows for merges performed with the default
  `GITHUB_TOKEN`, and GitHub Actions retains at most one pending job per
  concurrency group. Pass a **non-bypass** GitHub App installation token (with
  `contents: write`, `pull-requests: write`, `actions: read`, `statuses: read`,
  `checks: read`, and repository ruleset read access—e.g. `administration: read`
  or Rulesets/Metadata read access—so `current_user_can_bypass == "never"` can
  be verified affirmatively) via `secrets.CONARY_LAND_TOKEN` so every landing
  verifies non-bypass enforcement and triggers `push`-based trunk invalidation
  and re-evaluation of remaining open PRs.

### Required GitHub Ruleset on `main` for autonomous landing

To enforce the gate at the GitHub branch-protection layer (and satisfy
`conary-land.yml`'s server-side exact-tree precondition):

1. Require status check `conary/gate` (alongside your CI build/house checks).
2. Enable **Require branches to be up to date before merging**
   (`strict_required_status_checks_policy: true`).
3. Keep `required_approving_review_count: 0` in the ruleset so `R0`/`R1` PRs
   can auto-land once `conary/gate` passes, while `cn gate` enforces
   authorized non-author human approvals for `R2` and `review`-raised PRs.
4. Do not grant bypass permissions to the token used in `CONARY_LAND_TOKEN`.

See [`.github/workflows/gate.yml`](../.github/workflows/gate.yml),
[`.github/workflows/conary-land.yml`](../.github/workflows/conary-land.yml),
[`.github/workflows/gate-review-trigger.yml`](../.github/workflows/gate-review-trigger.yml),
and [`.conary/policy.json`](../.conary/policy.json) for Conary's live setup.

## Closed-loop red-trunk rollback (`cn undo --since-green` and `.github/workflows/conary-auto-undo.yml`)

Autonomous landing is paired with stateless, forward-revert rollback whenever
the default branch goes red:

### CLI usage

```sh
cn undo --since-green \
  --repo owner/repo \
  --default-branch main \
  --trunk "$FAILED_SHA" \
  --check cargo \
  --ignore-status conary/gate \
  --reason "cargo workflow failed on main" \
  --markdown-out "$RUNNER_TEMP/rollback.md"
```

`cn undo --since-green` walks first-parent history on the default branch via
GitHub's REST API (no local clone, daemon, or ledger required), finds the most
recent green commit within `--max-commits` (default 20, max 100), creates a
forward revert commit restoring that exact tree on `conary/undo-green/<trunk12>-<green12>`
(never rewriting history), merges live trunk if trunk moved concurrently, and
opens an idempotent rollback PR listing every culprit commit and PR since the
last green commit.

| Exit code | Meaning |
|---|---|
| `0` | Success (`status` in JSON is `already-green`, `dry-run`, `opened`, `existing`, or `already-attempted`). |
| `65` | Refused safely without writing (e.g., trunk is not red, trunk moved away from `--trunk`, trunk is already a Conary rollback commit, no green commit found within `--max-commits`, or trees are identical). |
| `75` | Transient GitHub API failure (retryable). |
| `1` | Unexpected or post-write failure (e.g., a rollback branch was written before a follow-up step failed). |

### Loop protection & idempotency

- **No rollback-of-rollback loops.** Commits carrying a `Conary-Undo-Green:`
  trailer or merged from `conary/undo-green/*` are refused automatically.
- **Deterministic branch & PR identity.** Each `(trunk, green)` pair maps to a
  single branch (`conary/undo-green/<trunk12>-<green12>`) and embeds a JSON
  marker `<!-- conary-undo-green: {"trunk":...,"green":...,"green_tree":...,"resulting_tree":...,"commits":[...],"prs":[...],"conflicts":...} -->`
  in the PR body. Re-running returns `existing` for an open rollback PR and
  `already-attempted` if that rollback was already merged or closed.

### Reusable workflow (`.github/workflows/conary-auto-undo.yml`)

Repositories can automate red-trunk recovery by calling
[`.github/workflows/conary-auto-undo.yml`](../.github/workflows/conary-auto-undo.yml)
pinned to a default-branch commit of `FieldmouseWorks/Conary`:

- **Default-branch boundary & zero repo checkout.** Refuses any ref other than
  `refs/heads/<default-branch>`, installs a verified `cn` binary in
  `$RUNNER_TEMP`, and runs `cn undo --since-green` purely against GitHub's API
  with serialized concurrency (`cancel-in-progress: false`). For `workflow_run`
  triggers, leave `trunk` empty so queued runs always reconcile the live
  default branch rather than dropping a newer failing commit under GitHub
  Actions' single-pending-job concurrency queue.
- **Conflict handoff & retry reconciliation.** When concurrent trunk commits
  conflict with the revert (`status == "opened"` with `conflicts == true`, or
  `status == "existing"` whose PR marker/mergeability reports conflicts),
  `conary-auto-undo.yml` retries transient GitHub API errors and creates or
  updates a single bot-owned GitHub Issue (requiring an exact first-line
  `<!-- conary-undo-conflict: <trunk>..<green> -->` marker, matching rollback
  PR reference, and matching numeric PR creator `.user.id`) linking the
  rollback PR, culprit commits/PRs, and conflict-resolution steps.
- **Token note.** Mint a short-lived GitHub App installation token per job
  (installation tokens expire after one hour; grant `contents: write`,
  `pull-requests: write`, `issues: write`, `checks: read`, `statuses: read`) or
  use a fine-grained PAT via `secrets.CONARY_UNDO_TOKEN` so newly opened
  rollback PRs trigger CI and `conary/gate` workflows without manual approval
  gates (GitHub suppresses PR events created by the default `GITHUB_TOKEN`, and
  repository settings that require maintainer approval for outside-collaborator
  PR workflows do not apply to a repository-installed App bot).

See [`.github/workflows/auto-undo.yml`](../.github/workflows/auto-undo.yml) for
Conary's dogfooded trigger (enabled by setting repository variable
`CONARY_AUTO_UNDO=true`).
