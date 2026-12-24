# Conary Canon

Conary is the signed provenance ledger for code on top of git and GitHub: every
change carries its intent and evidence, lands on trunk, and can always be
undone. This document describes Conary as it exists in this repository today.

## 1. Overview & Core Invariants

Conary is not a version control system and does not execute candidate builds or
tests. Agents and developers keep working with plain `git` and GitHub pull
requests; CI and standalone services produce evidence, and Conary records it.

Core invariants enforced by `conary-core` and `conary-github`:

- **Append-only signed op log:** every write appends an Ed25519-signed
  operation linked by `parent` to the previous `OpId`. No op, revision, or
  evidence record can be rewritten or deleted; undo is always a new change and
  new operations.
- **Immutable identifiers:** `ChangeId` is assigned randomly by Conary on first
  observation (never chosen by an author) and never changes. `RevisionId` is
  the frozen BLAKE3 derivation of `(base, head)` commits.
- **Policy-only classification:** a change's risk class is determined by
  machine-configured policy, never set or lowered by its author. PR labels can
  only raise it (`r2`, `review`).
- **Trunk movement:** trunk moving by a tracked PR records a `land` operation;
  trunk moving without a corresponding landing records an `outside` violation
  for the owner.
- **Attested evidence & negative runs:** evidence is recorded as observed, and
  only counts as attested when verified against its producer's cryptographic
  identity (GitHub Actions OIDC token on a trusted signer workflow + fresh
  runner, or a configured Ed25519 service producer key). A change adding or
  editing tests alongside non-test code requires a failing `negative` run on
  the base code with the new tests.
- **No prompt text in notes:** public git notes (`refs/notes/conary`) carry
  only the PR title summary, task reference, actor metadata, class, landing
  commits, and evidence summaries—never the PR body or prompt text.
- **Nix-free core libraries:** `conary-core`, `conary-github`, `conaryd`,
  `conary-mcp`, and `cn` depend only on standard Linux tooling, Rust, `git`
  (for `why` and `cn attest` git-object planning), and SQLite. Nix is an
  optional packaging wrapper.

## 2. Crate Map

All logic lives in the two libraries; the binaries remain thin layers over them:

- **`crates/conary-core`** — pure ledger model: IDs (`id.rs`), ops (`op.rs`),
  replay state (`ledger.rs`), on-disk layout (`layout.rs`), op log segments &
  checkpoints (`log.rs`, `reader.rs`), SQLite index (`index.rs`), class policy
  (`policy.rs`), note formatting (`notes.rs`), `why` blame resolution
  (`why.rs`), JSON-RPC protocol (`rpc.rs`), and MCP tool descriptors
  (`mcp.rs`).
- **`crates/conary-github`** — GitHub REST client (`api.rs`), multi-owner
  tokens (`tokens.rs`), account matching by numeric ID (`account.rs`), ETag &
  ETag & merge-base cache (`cache.rs`), anchor management (`anchor.rs`),
  two-phase ingest (`ingest.rs`), class evaluation (`class.rs`), stateless
  PR merge gate (`gate.rs`), review protocol adapters (`reviews.rs`), undo PR
  creation (`undo.rs`), note publishing (`notes.rs`), and CI / service
  attestation planning & verification (`attest.rs`).
- **`crates/conaryd`** — hardened read-only Unix-socket JSON-RPC daemon serving
  `conary_core::rpc` over `/run/conary/conaryd.sock`. It executes no `git`
  commands.
- **`crates/conary-mcp`** — MCP stdio server exposing the ledger's JSON-RPC
  calls as tools.
- **`crates/cn`** — operator and CI CLI (`cn init`, `sync`, `ingest`,
  `backfill`, `verify`, `log`, `why`, `at`, `search`, `class`, `gate`,
  `policy`, `undo`, `attest`, `cache`, `index`, `ledger`).

## 3. On-Disk Ledger Layout & Durability

The authoritative directory layout is declared in
[`crates/conary-core/src/layout.rs`](../crates/conary-core/src/layout.rs):

- Secret key: `key` (Ed25519 signing key, mode `0600`).
- Atomic-rename metadata: `key.pub`, `verified`, `manifest.json`.
- In-place writer files: `lock` (advisory writer lock), `ops.jsonl` (active
  append-only log), `anchor` (last checked anchor ref copy).
- Shared directories: `segments/` (sealed zstd-compressed op-log segments),
  `checkpoints/` (signed zstd-compressed ledger snapshots), `train/`
  (historical lock directory retained in layout classification).
- Private per-user rebuildable directories (`0700`): `cache/` (`cache.db` for
  ETags and merge bases) and `index/` (`ledger-index.db` SQLite WAL index +
  FTS5).

See [`docs/standalone.md`](standalone.md) for installation, systemd/NixOS
deployment, log rotation, crash recovery, rollback, and GitHub App permissions.

## 4. Data Model

### Identifiers (`crates/conary-core/src/id.rs`)

- **`ChangeId`**: 128 random bits formatted as 26 lowercase Crockford base32
  characters (`0-9a-hjkmnp-tv-z`), assigned only by `ChangeId::new()`.
- **`RevisionId`**: 32-byte BLAKE3 derived key (frozen context
  `"conary 2026-10-27 revision id v1"`) over length-prefixed `(base, head)`
  git commit IDs.
- **`OpId`**: 32-byte BLAKE3 derived key (frozen context
  `"conary 2026-10-27 op id v1"`) over the op's serialized `Unsigned` bytes.
- **`CommitId` / `TreeId`**: lowercase hex git object IDs (40 or 64 chars).

### Active Operations (`crates/conary-core/src/op.rs`)

Each line of `ops.jsonl` (and each sealed segment) contains one `Op` wrapping
`Unsigned { parent: Option<OpId>, at: i64, body: Body }` and its Ed25519
signature. Active `Body` variants:

- `Observe` — first sighting of `(repo, pr)` with `ChangeId` and `Actor`
  (`author.session` is read from a standalone `<!-- conary-session: <id> -->`
  marker, a `t3-thread://vN/<env>/<thread>` URI, or a
  `https://claude.ai/code/session_...` URL in the PR body outside fenced code
  blocks).
- `Intent` — PR `summary`, `body`, and extracted `task` (first `Closes`/`Fixes`/
  `Resolves`/`Refs` GitHub issue reference, falling back to a `t3-thread://` or
  `https://claude.ai/code/project/...` thread link; latest supersedes).
- `Revision` — `(base, head)` commit pair defining a `RevisionId`.
- `Evidence` — `(revision, kind, check, result, source, attest: Option<Attest>)`.
  Duplicate detection includes `attest`, so an unattested record can be
  upgraded append-only by recording the same result with `Some(attest)`.
- `Classify` — policy evaluation `(revision, class, because, docs, policy, raised)`.
- `Land` — trunk moved from `before` to `after` by `Authority` (with optional
  `landed_at` Unix ms timestamp).
- `LandedAt` — write-once backfill of `landed_at` for historical `Land` ops.
- `Outside` — trunk moved outside a `land` op (violation for the owner).
- `Close` / `Reopen` — PR closed without landing or reopened.
- `Undo` — marks a change as reverting one or more landed changes with `Asked`
  (`Change`, `Actor { session }`, or `Since { since }`) and `reason`.

### Anchor, Segments, Checkpoints & `cn verify`

- Every ledger write checks and fast-forwards `refs/conary/anchor` in
  `CONARY_ANCHOR_REPO` (`crates/conary-github/src/anchor.rs`), preventing
  silent truncation or log replacement.
- When `ops.jsonl` reaches 64 MiB or 100,000 ops (or on `cn ledger rotate`),
  the writer seals it into `segments/ops-<first>-<last>.jsonl.zst`, writes a
  signed `checkpoints/ckpt-<last>.json.zst` chaining `prev_checkpoint` and
  recording BLAKE3 digests of the segment and state, and atomically replaces
  `manifest.json`.
- `cn verify` verifies the anchor tip, every checkpoint signature, the newest
  checkpoint's state, and every op after it. `cn verify --full` streams every
  anchor move, every sealed segment, every op's hash link and signature, and
  every checkpoint state digest.

## 5. Class Policy

Policy evaluation (`crates/conary-core/src/policy.rs`, `cn policy`, `cn class`)
computes a change's risk class from the files touched by a revision:

- **`R0`** — landing changes nothing outside the repo (default when `live` is
  false/unset).
- **`R1`** — landing goes live (`live: true`), fully undoable by revert.
- **`R2`** — matches an `r2` path regex (checked on both `path` and rename
  origin `from`), exceeds GitHub's compared-file cap (`cut`), or carries the
  `r2` label.

Policy JSON keys (unknown keys are rejected):

- `r2` — regexes forcing `R2`.
- `docs` — regexes marking documentation paths.
- `notDocs` — regexes overriding `docs`.
- `live` — optional boolean setting default non-R2 class to `R1` vs `R0`.
- `repos` — per-repo (`owner/name`) additions; repo lists add to machine
  lists (never replace them) so no repo can remove a path from `R2`.

`ALWAYS_R2` is hardcoded as both `R2` and non-documentation and cannot be
overridden by policy: `AGENTS(.override)?.md`, `CLAUDE(.local)?.md`,
`^.github/`, `^.conary/`, and `(^|/)CODEOWNERS$`.

Labels `r2` and `review` (case-insensitive) raise a change's class or request
a review round; they can never lower classification. A policy file is
identified in `Classify` ops by its BLAKE3 file digest.

## 6. Ingest, Landing Authority & Reviews

Ingest (`crates/conary-github/src/ingest.rs`) reads GitHub REST state and
appends missing ledger ops idempotently:

- **Modes:** `pull` (single PR), `sync` (open + recently closed PRs across one
  or more repos), and `backfill` (all PRs oldest first).
- **Two-phase locking:** `gather` reads open PR results, timelines, and
  verifies attestations *before* acquiring the ledger writer lock; `sync`
  re-lists PRs under the lock, reuses gathered data when revision and
  `updated_at` still match, and only reads/verifies again when a PR was not
  gathered, moved revision, or is an unsettled closed PR.
- **Landing authority (`Authority`):**
  - Default (stewardless mode, empty `own_contexts`): direct GitHub PR merges
    onto trunk record `Land` with `Authority::Merge { login, id }`.
  - Optional steward mode (`own_contexts` contains non-train contexts): requires
    a passing status posted by a numeric ID in `reviewers` prior to merge,
    recording `Authority::Status { login, id }`. Unsettled merges stay `Outside`.
- **`ReviewAdapter`:** parses external PR reviews/comments authored by numeric
  IDs in `review_authors` into unattested `CheckKind::Review` evidence
  (`conary`, `codex`, or `custom` marker protocols).
- **Retarget isolation (`bound_elsewhere`):** results are bound to a revision
  only when they occurred after the PR's last `base_ref_changed` event and are
  not already bound to another revision sharing the same `head`.
- **Outside reconciliation:** `reconcile_outside_since` (CLI-only, stewardless
  mode only) appends `Reopen` + `Land` for previously recorded `Outside` +
  `Closed` direct merges whose earliest `Outside` op is at or after the given
  Unix-millisecond timestamp.

## 7. Evidence & Attestation

Wire formats, OIDC rules, negative runs, and service statements are specified
in [`docs/ci-attestation.md`](ci-attestation.md).

On the ledger side:

- **`Trust`** (`crates/conary-github/src/attest.rs`) holds machine-configured
  CI signer workflows (`CONARY_SIGNER_WORKFLOWS`), optional fresh self-hosted
  runner prefix (`CONARY_FRESH_RUNNERS`), and Ed25519 service producer keys
  (`CONARY_PRODUCER_KEYS`). Empty CI signers fail closed for CI attestations
  while still allowing configured service producers.
- **`Attest::GithubToken { statement, token }`** records verified CI gate and
  negative attestations; **`Attest::Service { statement, key, signature }`**
  records verified Ed25519 producer statements.
- **`stands_for(attest, run)`** returns `true` for a stored CI token whose
  `check_run_id` matches `run.id` and `run` carries no service statement,
  allowing repeat syncs to skip artifact downloads when `trust.holds(attest)` is
  also true. Service statements can be rewritten in check-run output, so
  `stands_for` always returns `false` for `Attest::Service` and they are
  re-verified from `output.text`.
- **Append-only upgrade:** when a check run was previously recorded with
  `attest: None` and later verifies under configured `Trust`, ingest appends a
  new `Evidence` op with `Some(attest)`. Once recorded, repeat syncs skip
  emitting any duplicate `attest: None` op.

## 8. Undo

Undo (`crates/conary-github/src/undo.rs`, `cn undo`) always opens a revert PR
on `conary/undo/<change>/<attempt>` (`undo_branch`) and records it as a new
change with a `Body::Undo` op:

- Selections: single change (`owner/repo#N` or `ChangeId`), `--actor SESSION`,
  or `--since MS --repo OWNER/NAME`.
- Mandatory nonblank `--reason` recorded permanently on the `Undo` op and at
  the top of the PR body (no secrets, personal data, or prompt text).
- Embedded HTML `Marker` (`<!-- conary-undo: ... -->`) is recognized only on
  the repo's own `undo_branch`; malformed or reasonless markers are refused
  individually (`Synced::refused`) without stopping syncs of other PRs.
- Reverting a change whose revert conflicts with later trunk commits still
  opens the revert PR so the conflict can be resolved like any PR.
- Competing undos coordinate via `make_way`: if another undo of the same
  target is already landed or open in the way, the rival stays closed rather
  than silently double-reverting.

## 9. Read Path

- **Git notes (`refs/notes/conary`, `note v1`):** published per repository on
  each landed trunk commit (`crates/conary-core/src/notes.rs`). Contains
  summary, task, actor, class, landing, and evidence—never the PR body.
  `Links::Left` (default) strips non-GitHub links from every note field;
  `Links::Kept` (via `--session-links` / `CONARY_SESSION_LINKS`) preserves
  session and thread links for opted-in repositories.
- **`cn why FILE:LINE`:** resolves line blame via `git blame` in the caller's
  checkout and matches the commit against the local ledger (or index), falling
  back to fetched `refs/notes/conary` in clones without a ledger.
- **`conaryd` & `conary-mcp`:** serve `change.get`, `change.list`,
  `evidence.query`, `landings`, `search`, and `at` (`crates/conary-core/src/rpc.rs`)
  over JSON-RPC 2.0 (Unix socket) and MCP stdio.
- **Time-travel (`at`):** replays ops up to a Unix-millisecond timestamp
  starting from the newest checkpoint at or before that time.
- **Index (`ledger-index.db`):** private rebuildable SQLite WAL cache with FTS5
  intent search (`cn search`, `cn index`). The signed op log remains the sole
  source of truth.

## 10. Historical Replay-Compatibility Types

A few types and `Body` variants remain in `conary-core` and `conary-github`
solely to verify and replay historical signed op logs written before stewardless
operation:

- `CandidateId` and train ops (`Join`, `Leave`, `Candidate`,
  `CandidateEvidence`, `Verdict`, `Release`, `Finish`, `Left`, `Member`).
- `TRAIN_CONTEXT` (`"conary/train"`) excluded from external checks and steward
  settlement.
- `Degraded` / `Restored` ops and supporting enums (`JobKind`, `Mark`,
  `Reading`).

New code paths do not emit these operations.
