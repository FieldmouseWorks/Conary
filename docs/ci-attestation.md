# CI attestations

How native CI and standalone services attest check results so Conary can count
them as evidence, with no Nix and no external pipeline dependency.
`cn attest` writes the subject and `predicate.json` for a Sigstore bundle and,
with `--sign`, the statement and the job's GitHub OIDC token as
`conary-attestation`. Services can also attest with their own Ed25519 keys
([below](#service-producer-attestations)).

This file's path is the attestations' predicate type URI (`#v1` and
`#negative-v1`): never move or rename it.

## Native CI attestation (`.github/actions/attest`)

Conary ships a Nix-free composite action at
[`.github/actions/attest/action.yml`](../.github/actions/attest/action.yml)
that downloads a verified Conary release `cn` binary outside the candidate
checkout, reads git objects alone (never executing candidate code), signs the
result with GitHub Actions OIDC, optionally publishes a Sigstore bundle on
public repositories, and uploads both `conary-attestation-<uuid>` and its
hashed log artifact.

A separate signing job runs after your test jobs so candidate code never runs
in the job that holds `id-token: write` (see [Checking one](#checking-one),
rule 5):

```yaml
permissions:
  contents: read

jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@<pinned-sha>
      - run: cargo test --workspace --locked

  attest:
    needs: [test]
    if: always() && github.event_name == 'push' && needs.test.result != 'cancelled'
    runs-on: ubuntu-latest
    permissions:
      contents: read
      id-token: write
      attestations: write
    steps:
      - uses: actions/checkout@<pinned-sha>
        with:
          sparse-checkout: .github/actions/attest
          sparse-checkout-cone-mode: false
          persist-credentials: false
      - uses: ./.github/actions/attest
        with:
          jobs: ${{ toJSON(needs) }}
```

- **Push to the default branch:** `job_workflow_ref` names the repository's own
  workflow and `job_workflow_sha` is on its default branch, satisfying rule 2
  directly.
- **Pull requests:** GitHub sets a PR workflow's `job_workflow_sha` to the
  synthetic PR merge commit, which is not on the default branch. To attest PR
  revisions or negative runs under rule 2, call Conary's reusable workflow
  [`.github/workflows/attest.yml`](../.github/workflows/attest.yml) pinned on
  Conary's default branch (so `job_workflow_sha` stays on
  `FieldmouseWorks/Conary`'s default branch and external callers do not need
  `./.github/actions/attest` in their checkout), and keep candidate commands in
  an unprivileged job without `id-token: write`.

### Reusable workflow (`.github/workflows/attest.yml`)

External repositories can call the reusable workflow for both pushes and pull
requests, pinning it to a commit SHA on `FieldmouseWorks/Conary`'s default
branch:

```yaml
permissions:
  contents: read

jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@<pinned-sha>
      - run: cargo test --workspace --locked

  attest:
    needs: [test]
    if: always() && needs.test.result != 'cancelled'
    uses: FieldmouseWorks/Conary/.github/workflows/attest.yml@<pinned-sha>
    permissions:
      contents: read
      id-token: write
      attestations: write
    with:
      jobs: ${{ toJSON(needs) }}
```

Because `cn attest ci` calls `trusted_caller()` to ensure the candidate's
`.github` tree matches `origin/<default_branch>:.github`, pull requests that
modify `.github/` should skip the `attest` job (otherwise `attest` refuses to
sign untrusted CI wiring). Configure `CONARY_SIGNER_WORKFLOWS` with
`FieldmouseWorks/Conary/.github/workflows/attest.yml` so verifiers trust tokens
issued by the reusable workflow.

## v1

Each CI attestation is signed with the signing job's own GitHub OIDC identity:
GitHub signs a token naming the repository, the workflow that asked for it
(`job_workflow_ref` and `job_workflow_sha`), the commit the job checked, and
the run. A public repo's job can also turn that into a
[Sigstore](https://www.sigstore.dev/) bundle; a private repo signs with the
token itself (both below). Either way it attests the same subject and
predicate.

### Subject

The subject is a short text, and its SHA-256 is the subject's digest:

- for a PR, `conary revision v1\n<base>\n<head>\n`, named `conary-revision`,
  where `<base>` is the merge base of the head and the base branch and
  `<head>` is the PR's head;
- for a push, `conary commit v1\n<commit>\n`, named `conary-commit`, the commit
  pushed;
- for a dispatched check, `conary deferred v1\n<commit>\n<dispatch-id>\n`,
  named `conary-deferred`.

Commit ids are lowercase hex, and every line ends in `\n`.

### Predicate

Its type is `https://github.com/FieldmouseWorks/Conary/blob/main/docs/ci-attestation.md#v1`:

```json
{
  "result": "pass",
  "revision": { "base": "<merge base>", "head": "<PR head>" },
  "tree": "<tree id of the commit checked>",
  "skipped": ["agents"],
  "log": { "sha256": "<hex>", "artifact": "gate-log-<uuid>" }
}
```

- `result`: `pass` when every job succeeded, and otherwise `fail` or `error`.
  A cancelled run attests nothing.
  - `fail`: a check, or what is being checked, failed. A signer that cannot
    distinguish that from a broken runner or harness says `fail` of both.
  - `error`: the check runner or harness broke without judging the change.
    Only `pass` counts as a passing gate.
- `revision`: the subject's revision, or `null` for a push or deferred check.
- `tree`: the exact git tree the gate ran on. For a PR that is the head merged
  onto the base branch's tip as the job found it, never a different tree.
- `skipped`: checks the run evaluated without executing. They passed
  evaluation only; the verifier decides whether a result with skipped checks
  is acceptable.
- `log`: the SHA-256 of the gate's summary or output, and the name of the run's
  artifact that keeps it, unique per job.
- `error`: with the result `error`, why the gate broke, as one line of text
  after `log`; left out otherwise. `cn attest commit`, `cn attest deferred`,
  and `cn attest revision` take it as `--error`.

Verifiers ignore unknown extra fields on older predicates so previously signed
statements remain readable.

### Public repos: a Sigstore bundle

GitHub's [`actions/attest`](https://github.com/actions/attest) writes a
Sigstore bundle to the repository's attestations API. Its certificate carries
the token's claims. Anyone can verify a subject file with stock tools:

```sh
gh attestation verify <file> --repo <owner>/<repo> \
  --signer-workflow "$SIGNER_WORKFLOW" \
  --predicate-type https://github.com/FieldmouseWorks/Conary/blob/main/docs/ci-attestation.md#v1
```

(`gh` looks for SLSA provenance unless given `--predicate-type`.)

### Private repos: the job's own token

A private repo receives no Sigstore bundle, so the signing job signs with its
own OIDC token: the job requests a token whose audience names the digest of
what it attests.

The statement is the subject, then the predicate as one line of JSON, then
`\n`. The job requests a GitHub OIDC token with audience
`conary-attestation:v1:sha256:<hex>` (the statement's SHA-256 in lowercase
hex) and saves the statement followed by the token as `conary-attestation`
inside an artifact named `conary-attestation-<uuid>`, sharing `<uuid>` with its
log artifact. The token is the file's last line.

## Negative runs

A change that adds or edits tests alongside non-test code needs a `negative`
record proving its new tests fail on the base code. `cn attest prepare-negative`,
`cn attest judge-negative`, and `cn attest ci` plan and attest negative runs
using plain `git`.

- **Dedicated test files and compiler-backed Cargo verification.** A path is a
  test file when it matches one of the patterns in
  [the trusted planner](../crates/conary-github/src/attest/ci.rs) (`tests/`,
  `**/tests.rs`, `**/tests/**`, `*_test.*`, `*.test.*`, `*.spec.*`, etc.).
  These rules are fixed in trusted code so a PR cannot choose its own judge.
  For Cargo/Rust repositories, `cn attest judge-negative` runs compiler-backed
  verification whenever `--cargo` is passed or when `--repo` is supplied and
  `Cargo.toml` exists in `base_tree` or `head_tree`: it materializes
  `base_tree`, deletion controls, `negative`, and `head_tree` directly from git
  objects and queries `cargo metadata`, `cargo build`, `cargo test --no-run -v`, `rustc --emit=mir`, test
  binary `--list` / `--list --ignored`, and workspace-unified `cargo test
  --workspace --doc -- --list`. Any added or modified inline `#[cfg(test)]` /
  `#[test]` item, doctest, custom `harness = false` target, or test-only
  fixture outside dedicated test paths—or any test path that is also a
  production input (`include!`, `include_str!`, symlink, path dependency, or
  `build.rs` input/output)—fails closed rather than receiving `none` or a false
  `fail`.
- **Whether it needs one.** Comparing merge base to head (renames treated as
  delete plus add): if the change adds or modifies a dedicated test file and
  modifies non-test code too, it needs a negative run. Otherwise (tests only,
  no tests, or test deletions/pure moves only) it needs none, and attests
  `none` only after verifying `head_tree` passes and (for Cargo) no inline
  tests, doctests, or custom-harness assertions changed. An added test path is
  a pure move when the same change deletes a test path with the identical mode
  and blob ID (one deletion covers at most one addition); git similarity scores
  never count. Beside any other added or changed test file, moved paths are
  included in the negative tree like the rest.
- **The negative tree.** The merge base's tree with the head's version of each
  dedicated test file the PR changes (added, changed, or deleted).
- **Running and judging.** Run the test suite on the planned trees without
  `id-token: write`. `cn attest judge-negative` runs old-code controls
  (`base_tree` and any deletion controls) BEFORE compiling or executing any
  candidate tree, requires a passing `head_tree` control before attesting
  `none` or `fail` (whereas a `pass` result on `negative` is reported directly
  so the job fails without attesting passing evidence), and accepts repeatable
  `--fail-exit-code` values (defaulting to `1`; exit `101` for `cargo test`
  requires `--build` and `--repo`). For Cargo repositories,
  `judge-negative` isolates per-process test and `rustdoc --test` runs over
  anonymous pipes and a `SO_PEERCRED`-verified Unix socket, chains configured
  `.cargo/config*` target runners, binds compiled and executed artifacts to
  each tree's exact git blob hashes and compiler flags, and verifies full
  target-qualified execution coverage and failure attribution. If the negative
  tree fails because of the new tests and every control passes, the result is
  `fail`. If every check passes on the negative tree, the result is `pass`.

The subject is `conary negative v1\n<base>\n<head>\n`, named
`conary-negative`, distinct from gate subjects so a negative can never be read
as a gate pass. Its predicate type is
`https://github.com/FieldmouseWorks/Conary/blob/main/docs/ci-attestation.md#negative-v1`:

```json
{
  "result": "fail",
  "revision": { "base": "<merge base>", "head": "<PR head>" },
  "tree": "<the negative tree>",
  "tests": ["crates/conary-core/src/ledger/tests.rs"],
  "checks": ["crates"],
  "skipped": [],
  "unrun": [],
  "log": { "sha256": "<hex>", "artifact": "negative-log-<uuid>" }
}
```

- `result`: `fail` when a check failed on the negative tree because of the new
  tests; `pass` when every check passed and ran every new test; `skipped` when
  every check built passed but some relevant checks were skipped or some new
  tests went unrun; `none` when no negative run is needed (`tree` is `null` and
  lists are empty); `error` when the negative run could not judge the change,
  with a one-line reason in `error` after `log` (`cn attest negative --result
  error --error WHY`).
- `tests`: the test files the PR changes.
- `checks`: the checks run against the negative tree.
- `skipped`: relevant checks that were not run.
- `unrun`: new tests no passing check ran.
- `error`: with result `error`, a one-line explanation after `log`; left out
  otherwise.

The job's check run concludes `success` for `fail`, `skipped`, or `none`, and
`failure` for `pass` or `error`. Only `fail` and `none` satisfy a negative
requirement. Verification uses the same rules as gates, with the negative
subject and predicate.

### A failure the negative tree made

The negative tree removes each test file the PR deletes (including the old path
of a moved file). If the base code still references that file, the build fails
before any test runs regardless of assertions. When a PR deletes a test file,
a failure on the negative tree counts only when the removal is not its cause:
either the base with only those files removed still passes, or the command still
fails with them restored alongside the new tests. Otherwise nothing is
attested. Conary's planner implements this rule in
[`attest/ci/removal.rs`](../crates/conary-github/src/attest/ci/removal.rs).
The base-only control trees run first so no new test executes before they do.

## What doesn't get one

A run with no OIDC token, such as a fork PR or Dependabot PR. Its result is
still CI, just not attested evidence: verification fails closed when no valid
attestation exists.

## Checking one

A verifier (`conary-github`'s `attest`) accepts a CI attestation as evidence
only when all of the following hold:

1. **GitHub signed it:** the Sigstore bundle verifies against Sigstore's public
   trust root, or the OIDC token verifies against GitHub's published keys
   (`https://token.actions.githubusercontent.com/.well-known/jwks`, RS256),
   from issuer `https://token.actions.githubusercontent.com`. Keys are cached
   no longer than `Cache-Control: max-age` (at most one hour) and refreshed at
   most once a minute on an unknown key id.
2. **Trusted signer workflow on its default branch:** the token's
   `job_workflow_ref` matches one of the machine's configured trusted signer
   workflows (`Trust.signers`, configured via `CONARY_SIGNER_WORKFLOWS` as a
   comma-separated list or repeatable `--signer-workflow` on `cn attest job`),
   each named `owner/repo/.github/workflows/FILE`. An empty signer list fails
   closed for CI attestations (while still allowing configured service
   producers). The token's `job_workflow_sha` must be on that **matched**
   signer's repository default branch, and the token's `repository` must match
   the change's repository. A branch copy or a PR's synthetic merge commit
   never counts. Previously kept attestations continue to hold only while their
   matched signer remains in the configured list.
3. **Exact subject and predicate:** the subject digest matches the commit,
   revision (`base` and `head`), or deferred dispatch being verified, and the
   predicate's `revision` and `tree` match exactly.
4. **Correct type:** the bundle predicate type or token audience matches this
   document's `#v1` (or `#negative-v1`).
5. **Fresh runner:** the job ran on a runner nothing candidate-controlled ran
   on before or beside it as the same user:
   - a GitHub-hosted runner (`runner_environment` is `github-hosted`); or
   - a single-use self-hosted runner whose GitHub-recorded `runner_name`
     (`GET /repos/{owner}/{repo}/actions/jobs/{job}`) starts with the
     machine's configured fresh-runner prefix (`CONARY_FRESH_RUNNERS`).

   A persistent runner shared across jobs can leak token-request credentials or
   tamper with later jobs, so tokens from non-fresh runners never count.

Tokens must also bind the statement to the check run:

6. Its audience matches the SHA-256 digest of the exact statement it came with
   (`conary-attestation:v1:sha256:<hex>`).
7. Its `check_run_id` matches the completed check run being verified, and the
   check run's conclusion agrees with the attested result (`success` for a
   passing gate).
8. For a push (`conary commit v1`), its `sha` matches the subject's commit.
   For a PR revision (`conary revision v1`), `sha` is GitHub's synthetic merge
   commit, and the signed statement binds `base`, `head`, and `tree`.

Inside the signing job, no candidate code executes as the job's user: only
trusted Conary binaries, git, and actions pinned to commit SHAs run there.
Expired tokens remain valid evidence after verification because the token is
stored verbatim in the ledger at verification time, while live doors (below)
always reject expired tokens.

Because caller workflows can report skipped checks, the predicate records
`skipped`, and the verifier's caller decides whether skipped checks are
acceptable (`attest::skipped` reads both `conary commit v1` and
`conary revision v1`).

## A job's own token

A door on a machine that accepts artifacts from CI can verify a bare GitHub
Actions OIDC token with Conary instead of re-implementing these rules:

```sh
cn attest job \
  --audience "$AUDIENCE" \
  --repo owner/repo \
  --signer-workflow owner/ci/.github/workflows/build.yml \
  --signer-workflow owner/app/.github/workflows/ci.yml
```

`cn attest job` reads the token on stdin (never in argv), accepts repeatable
`--signer-workflow` flags or comma-separated `CONARY_SIGNER_WORKFLOWS` (blank
or empty entries are rejected), and enforces rules 1, 2, 4, and 5 against the
matched signer's repository default branch. There is no statement: `--audience`
names what the job hands over (in the door's own format), and
`conary-attestation:v1` audiences are refused. The token must be live (`exp` not
past and `nbf` not in the future, within 60 seconds skew), and its `repository`
must match one of `--repo`.

On success, `cn` prints JSON containing `repository`, `visibility`, `event`,
`ref`, `sha`, `workflow` (the matched signer workflow), `workflow_sha`, and
`runner` (when self-hosted). On refusal, it exits `65`.

## Service Producer Attestations

A machine can trust Ed25519 keys for standalone services (reviewers, judges, or
test runners) alongside CI attestations using the same `attest::attested`
verifier. An unsigned check run or plugin answer grants no trust.

### Machine configuration

Supply a JSON file of trusted public keys:

```json
[
  {
    "name": "judgment-service",
    "key": "BASE64URL_ED25519_PUBLIC_KEY",
    "checks": ["conary/judgment"]
  }
]
```

`key` is the 32-byte Ed25519 public key encoded as unpadded base64url. Each key
belongs to one producer (multiple keys may share a producer name during
rotation). `checks` is a nonempty list of exact check names or prefixes ending
in `*`; `*` alone is refused. Unknown fields, weak or invalid keys, and
duplicate keys are errors.

An empty CI signer list (`Trust.signers`) still trusts configured service
producers. Removing a key or narrowing its `checks` prevents previously
recorded service evidence from holding again without modifying or deleting its
ledger record. Keep private signing keys and the public-key config outside
author control.

### Signed statement v1

A service posts these exact UTF-8 bytes (including the trailing newline) as the
reporting check run's `output.text`:

```text
conary service v1
{"producer":"judgment-service","repository":"owner/repo","revision":{"base":null,"head":"COMMIT"},"tree":"TREE","check":"conary/judgment","definition":null,"result":"pass","log":{"sha256":"LOG_SHA256"}}
ed25519 PUBLIC_KEY SIGNATURE
```

The Ed25519 signature covers the header line and single JSON predicate line,
each ending in `\n`. `PUBLIC_KEY` and 64-byte `SIGNATURE` are unpadded
base64url. Verification checks the exact statement bytes without reserializing
them. The library exports `attest::service::{Statement, Revision, Log, sign}`
for constructing this format. Unknown versions and predicate fields are
refused, `definition` is always present (`null` included), input is limited to
64 KiB, and a failing service statement never falls back to CI.

The signed `producer` must match the key's configured identity, the key must be
trusted for `check`, `check` must match the check run's name, and `definition`
must match the expected definition digest (or `null` when none is configured).
CI attestations carry no definition digest, so checks requiring a definition
count only from a service. Repository names compare case-insensitively;
commits and trees compare exactly.

- For a commit result: `revision.base` is `null`, `revision.head` is the
  commit, `tree` is its exact tree, and `result` must be `pass` with a
  completed `success` check run (`attest::service::signed` also reads `fail`
  with `failure` for status tracking).
- For a negative result: `revision.base` and `revision.head` name the PR's
  merge base and head, `tree` is the negative tree (`null` for `none`),
  `fail`/`none` require a `success` conclusion, and `pass`/`error` require
  `failure`. Only `fail` and `none` satisfy a negative requirement.
- `log.sha256` is the lowercase hex SHA-256 of the producer's log or receipt.

The verified statement, public key, and signature are kept verbatim in
`Attest::Service` on the immutable evidence operation. Because a check run's
output can be rewritten after publication, `attest::stands_for` always returns
`false` for `Attest::Service`, so callers re-verify from the check run's
current output.

### Verification

`cargo test -p conary-github service` exercises service producer verification
(altered results, logs, revisions, trees, wrong repos/checks/definitions,
unknown or weak keys, malformed signatures, key removal, and empty CI signer
lists).
