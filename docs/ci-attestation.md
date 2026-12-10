# CI attestations

How a repo's CI attests its gate's result, so Conary can count it as evidence
(security and identity in [the Canon](https://github.com/FieldmouseWorks/burrow/blob/main/docs/CANON.md)). burrow's shared flake
workflow (`flake-check.yml`) produces this format, and services can attest
with their own keys ([below](#service-producer-attestations)).
`cn attest` writes its subject and `predicate.json`, for a bundle, and with
`--sign` the statement and the job's token as `conary-attestation`.

## v1

Each attestation is signed with the job's own GitHub OIDC identity: GitHub
signs the job a token naming the repo, the workflow that asked for it
(the signer workflow, such as burrow's `flake-check.yml`, at a commit), the
commit the job checked and the
run. A public repo's job turns that into a [Sigstore](https://www.sigstore.dev/)
bundle; a private repo's signs with the token itself (both below). Either way
it attests the same subject and predicate.

### Subject

The subject is a short text, and its SHA-256 is the subject's digest:

- for a PR, `conary revision v1\n<base>\n<head>\n`, named `conary-revision`,
  where `<base>` is the merge base of the head and the base branch and
  `<head>` is the PR's head: the revision as [the Canon](https://github.com/FieldmouseWorks/burrow/blob/main/docs/CANON.md)
  defines it;
- for a push, `conary commit v1\n<commit>\n`, named `conary-commit`, the commit
  pushed.

Commit ids are lowercase hex, and every line ends in `\n`.

### Predicate

Its type is `https://github.com/FieldmouseWorks/Conary/blob/main/docs/ci-attestation.md#v1`:

```json
{
  "result": "pass",
  "revision": { "base": "<merge base>", "head": "<PR head>" },
  "tree": "<tree id of the commit checked>",
  "skipped": ["agents"],
  "log": { "sha256": "<hex>", "artifact": "flake-log-<uuid>" }
}
```

- `result`: `pass` when the gate succeeded, and otherwise `fail` or `error`.
  A cancelled run attests nothing.
  - `fail`: a check, or what's being checked, failed. A signer that can't
    tell that from a gate that broke says `fail` of both.
  - `error`: the gate broke, so it says nothing about the change. A signer
    that can tell says `fail` only where its gate said so and `error` of
    anything else, since a gate that broke can't be counted on to say it
    did. Which is which is the signer's to say: for burrow's workflow,
    ["A gate that breaks"](https://github.com/FieldmouseWorks/burrow/blob/main/crates/burrow-flake-check/README.md#a-gate-that-breaks)
    does.

  Only `pass` counts. The train's second try doesn't read the other two
  apart (the train in [the Canon](https://github.com/FieldmouseWorks/burrow/blob/main/docs/CANON.md), Red).
- `revision`: the subject's revision, or `null` for a push.
- `tree`: the tree the gate ran on. For a PR that is the head merged onto the
  base branch's tip as the job found it (the workflow's merge step), never
  the head's own tree and never a landed one
  (evidence in [the Canon](https://github.com/FieldmouseWorks/burrow/blob/main/docs/CANON.md), rule 3).
- `skipped`: checks the caller asked to evaluate but not build (its
  `build-skip`). They passed evaluation only, and their evidence comes from
  wherever the caller says they do run.
- `log`: the SHA-256 of the gate's output, and the name of the run's
  artifact that keeps it, its own for each job.
- `error`: with the result `error`, why the gate broke, as one line of
  text, after `log`; left out otherwise. `cn attest commit` and
  `cn attest revision` take it as `--error`.
- `gate`: which gate ran, as burrow's workflow names it with `gate-reuse`
  on, after the fields above; left out otherwise. Only the
  [gate-reuse lookup](https://github.com/FieldmouseWorks/burrow/blob/main/docs/CANON.md) reads it.

### Public repos: a Sigstore bundle

GitHub's [`actions/attest`](https://github.com/actions/attest) makes the
bundle and keeps it in the repo's attestations API. Its certificate carries
the token's claims. So Conary finds a revision's attestations by hashing the
subject and asking `GET /repos/{owner}/{repo}/attestations/sha256:{digest}`,
and anyone can check one with stock tools: write the subject to a file and
run

```sh
gh attestation verify <file> --repo <owner>/<repo> \
  --signer-workflow "$CONARY_SIGNER_WORKFLOW" \
  --predicate-type https://github.com/FieldmouseWorks/Conary/blob/main/docs/ci-attestation.md#v1
```

(`gh` looks for SLSA provenance unless it's given the predicate type.)

### Private repos: the job's own token

A private repo gets no Sigstore bundle
([the Canon](https://github.com/FieldmouseWorks/burrow/blob/main/docs/CANON.md) says why, and why no key on
the runner signs instead), so its job signs with the token itself: a token's
audience is any text the job asks for, and the job asks for one that names
the digest of what it attests.

The statement is the subject, then the predicate as one line of JSON, then
`\n`. The job asks GitHub for a token whose audience is
`conary-attestation:v1:sha256:<hex>`, the statement's SHA-256 in lowercase
hex, and keeps the statement and the token, in that order, as the file
`conary-attestation` in an artifact of the run named
`conary-attestation-<uuid>`, the same `<uuid>` as its log's. The token is the
file's last line.

## Negative runs

[Rule 2](https://github.com/FieldmouseWorks/burrow/blob/main/docs/CANON.md) asks a change that adds a test for a
`negative` record: its new tests run on the old code, failing.
burrow's workflow makes it on same-repo PRs and attests it with a subject
and predicate of its own.

- **Test files.** A path is a test file when it matches one of the patterns
  in [the trusted planner](../crates/conary-flow/src/attest/ci.rs). They
  aren't an input: the caller's workflow comes from the PR, and a PR mustn't choose
  its own judge.
- **Whether it needs one.** The PR's changes, from its merge base to its
  head, renames as the path left and the path made: if they add or change a
  test file and change anything else too, it needs a negative. Otherwise
  (tests alone, no tests, or test files only deleted) it needs none, and the
  job attests that. A change that tidies tests beside code no test of it
  catches is two changes: the tidy alone needs none.
  A test file that only moved adds no test. An added test path is a move
  when the same change deletes a test path with the identical mode and blob
  ID, one deleted file accounting for one added file at most; git's
  similarity score never counts, so a file edited as it moved, or moved in
  from a path that is no test path, is a changed test. A PR whose test
  changes are only such moves and deletions needs none: moving a declared
  test module (`mod tests;` to a `#[path]`) means editing the code that
  declares it, and that edit is code changed with no test. Beside any other
  added or changed test file, the move is listed and put in the negative
  tree like the rest. The limit: an identical file can read differently at
  its new path (`super::`, `include_str!` or a `#[path]` of its own resolve
  from there), and that isn't seen.
- **The negative tree.** The merge base's tree with the head's version of
  each test file the PR changes: added, changed, or deleted.
- **What it builds.** The flake's checks whose derivation on the negative
  tree differs from the merge base's: those that read a changed test file,
  and any that take the whole tree as their source rather than a filtered
  one. Every other check builds what it built on the base, which passed
  there. If any of those checks fails (a test failing, a check that doesn't
  evaluate, or the tests not compiling against the old code), the new tests
  failed on the old code, unless the tree made that failure
  ([below](#a-failure-the-negative-tree-made)). A check the caller's
  `build-skip` names isn't built here.
- **What runs a test.** Reading a test file isn't running it: a formatter,
  a lint or a secrets scan reads every file. A check says which tests it
  runs as its `testFiles`, git glob pathspecs from the repo's root, in the
  base's flake (burrow's `lib/project.nix` says how); one that doesn't say
  runs every test it reads. If every check built passes, a new test passed
  on the old code only where one of them runs it. A new test none of them
  runs is `unrun`: the negative sees only the flake, and where that test
  fails, if anywhere, is for the gate that runs it to say.

The subject is `conary negative v1\n<base>\n<head>\n`, named
`conary-negative`: the PR's revision, under a name of its own, so a negative
can never be read as the gate's result for that revision. The predicate's
type is `https://github.com/FieldmouseWorks/Conary/blob/main/docs/ci-attestation.md#negative-v1`:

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

- `result`: `fail` when a check failed on the negative tree and the new
  tests, not a test file it took away, are what fail it, which is what
  rule 2 asks for; `pass` when every one passed and each new test is run by
  one of them; `skipped` when every one built passed but some that read the
  tests weren't built (`build-skip`) or some new tests none of them runs
  (`unrun`), so where they'd fail is for wherever those are built or run;
  `none` when the PR needs no negative (`tree` is then `null`, and the
  lists empty); `error` when the negative run could not judge the change
  (for example, the base check flaked or infrastructure broke), with its
  one-line reason in `error` after `log` (`cn attest negative --result error
  --error WHY`, matching the gate predicate's `error`). A negative run that
  broke without attesting anything is also treated as uncertain.
- `tests`: the test files the PR changes.
- `checks`: the checks it built (or that didn't evaluate), those whose
  derivation differs from the base's.
- `skipped`: those it would have built but `build-skip` names.
- `unrun`: the new tests no check that passed runs.
- `error`: with the result `error`, why the negative run could not tell, as
  one line of text, after `log`; left out otherwise.

The job's check run is named `negative`, and concludes `success` when the
result is `fail`, `skipped` or `none`, and `failure` when it's `pass` (a red
check that says the new tests don't test the change) or `error` (uncertain;
no PR verdict). Only `fail` and `none` count as a change's negative. A private repo signs the
statement with the job's token as above, under the same audience format.
Checking one is as for the gate's result, with this subject and predicate,
and rule 7's conclusion reads `success` for `fail`, `skipped` or `none`.

A train asked for negatives (the flow's `evidence.negative` CHECK, being
the caller's job and then `negative`) lets a change join only once the
latest run of that check on its head is attested this way for the revision
joining, and says `fail` or `none`. What it checked is recorded as that
revision's `negative` evidence, with its attestation, and counted from the
ledger after: `fail` and `pass` as what the new tests did on the old code,
`none` as itself.

### A failure the negative tree made

The negative tree takes away each test file the PR deletes, a moved one's
old path included. Where the old code names that file (a `mod` line, a
list of test files), the command or check fails there before any test runs,
whatever the tests assert. So where the PR deletes a test file, a failure
on the negative tree counts only where the removal isn't its cause: the
base with only those files taken away passes, or the command fails with
them put back beside the new tests. Otherwise nothing is attested. The tree,
the subject and the predicate don't change; the trees that judge a failure
are never signed.

The signer judges by one rule, which
[burrow's README](https://github.com/FieldmouseWorks/burrow/blob/main/crates/burrow-flake-check/README.md#a-failure-the-negative-tree-made)
states in full, with its limits: what a file the PR replaced is (a Rust
module's other spelling, a file made a directory), and the controls that
decide whether it stays away or goes back beside its replacement. burrow
judges each flake check, and Conary's planner holds the same rule
([the rule](../crates/conary-flow/src/attest/ci/removal.rs)). The trees of
old code alone run first, as far as a failure on the negative tree would need
them, so no new test has run on the machine when they do: nothing one leaves
behind (a process, a file) can make them pass. So where a PR deletes a test
file, the command runs on old code alone even where the negative tree
passes.

## What doesn't get one

A run with no OIDC token, such as a fork's PR or one Dependabot opened. Its
result is still CI, just not evidence: anything without a valid attestation
fails closed.

## Checking one

A verifier takes an attestation as evidence only when all of these hold.
Conary's train checks a private repo's token this way (`conary-flow`'s
`attest`): on its candidate's commit, and on a PR's negative run when it's
asked to. The flow's landing gate checks each run of a check
`evidence.require` names on a head that lands itself, and the flow's CI
reader asks the same of each such run before it reads that check green,
once for each run, keeping its verdict by the run's id: a job of that name
from a workflow the PR edited reads pending, not yet proved, and only the
gate's verdict ever counts. The [gate-reuse lookup](https://github.com/FieldmouseWorks/burrow/blob/main/docs/CANON.md) checks a push's or a PR
revision's gate the same way, to count it for another commit of the tree it
ran on. Nothing checks a bundle yet.

1. GitHub signed it: the bundle verifies against Sigstore's public trust
   root, or the token against GitHub's published keys
   (`https://token.actions.githubusercontent.com/.well-known/jwks`, RS256),
   from the issuer `https://token.actions.githubusercontent.com`. A
   verifier keeps the keys no longer than the answer's `Cache-Control:
   max-age` (an hour at most), never past it, and asks afresh, at most once
   a minute, when a token names a key the kept ones don't have.
2. The signer workflow (the token's `job_workflow_ref` and
   `job_workflow_sha`, which the certificate carries too) is the one the
   machine running the train names, at a commit on its repo's default
   branch, and the token's repo is the change's repo. The machine names it
   as `owner/repo/.github/workflows/FILE`, the way `gh attestation verify
   --signer-workflow` takes it (`CONARY_SIGNER_WORKFLOW`, or the flow's
   `evidence.signer`), with no default, such as burrow's
   `flake-check.yml`. A branch of the signer's repo, or a PR's own run of
   the workflow it changes, can sign anything, so neither counts. What the ledger kept counts again (a gate's pass read on a
   later step, a revision's negative when it joins again) only while its
   token names the signer the machine names now; a green verdict already
   recorded stands as it was decided.
3. The subject's digest is the one for the revision (or the commit) asked
   about, and the predicate's `revision` says the same.
4. It's this page's `#v1`: the bundle's predicate type, or the token's
   audience.
5. The job ran on a runner started fresh for it, which nothing the
   candidate controls ran on before it or runs beside it as its user:
   - a GitHub-hosted runner, a VM of its own for each job (the token's
     `runner_environment`, which the certificate carries too, is
     `github-hosted`); or
   - a self-hosted runner registered just in time for that one job, in a
     user and a state directory nothing ran in before, whose name starts
     with what the machine running the train names its fresh runners by
     (`CONARY_FRESH_RUNNERS`, or the flow's `evidence.fresh`). GitHub's
     record of the job
     (`GET /repos/{owner}/{repo}/actions/jobs/{job}`) says which runner took
     it, and only the launcher that starts fresh runners registers ones with
     such a name: registering a runner takes the repo's or the
     organization's runner administration, which no workflow has.

   A runner that takes job after job runs each as the same user. Any job
   before the signing one, such as one the candidate's own workflow adds,
   can leave a process behind that reads the next job's token request
   credentials from its environment and asks for a token in that job's name
   with any audience, or change files the next job runs, or read the
   runner's own credentials and take its jobs. Nothing in the token tells
   those apart from the job's own, so nothing from such a runner counts.

   That is all a fresh runner guards against: a stale or poisoned CI job.
   It doesn't hold against a session on the runner's machine that wants to
   cheat, wherever that session can become the launcher's user: such a
   session can register
   its own runner under such a name, or take a registration
   before its runner does, and sign whatever it likes. Root on the machine
   is outside what any attestation from it proves
   ([the Canon](https://github.com/FieldmouseWorks/burrow/blob/main/docs/CANON.md)).

A token also has to bind its statement to its run:

6. Its audience is the one for the statement it came with.
7. Its `check_run_id` is the check run being counted. That check run, as
   GitHub reports it, is on the subject's commit (a PR's is on its head), has
   completed, and concluded `success` when the result is `pass`. So a token
   taken from one run can't say another passed: the run's own conclusion has
   to agree.
8. For a push, its `sha` is the subject's commit too. (A PR's is GitHub's
   merge as the event found it, which the job doesn't check.)

Inside the signing job, nothing of the candidate's runs as the job's user.
burrow's `flake-check.yml` evaluates its flake and builds
it in nix-daemon's sandbox, as Nix's build users, and runs only burrow's own steps and actions
pinned to commits. That is part of what rule 2's signer workflow
guarantees, so a signer that ran the candidate's code as the job's user
would break rule 5's reason for counting it, and a machine names only a
workflow that keeps to this.

A token expires minutes after the job asks for it; that only stops it being
used to sign in somewhere (such as [a door](#a-jobs-own-token)), and doesn't
bear on checking it as evidence. GitHub can drop a
key from its published set later, so the verifier checks a token when it
records it, and the ledger keeps the token with the evidence.

The caller's own workflow can change what it passes in (`build-skip` among
them), and a PR's run takes that workflow from the PR. So the predicate says
what was skipped, and the policy that counts the evidence decides whether a
result with skipped checks is enough. The flow's counts none; the train's
counts one only once each check it skipped is a required machine proof of
the same candidate (the train in [the Canon](https://github.com/FieldmouseWorks/burrow/blob/main/docs/CANON.md)).

## A job's own token

A door on the machine that takes something from CI, such as burrow's build
store taking a job's builds, admits the job by the same rules, asked of
Conary rather than copied: `cn attest job --audience AUDIENCE` reads the
token on stdin (never an argument, where any process could read it) and
holds it to rules 1, 2, 4 and 5 under the machine's signer workflow and
fresh runners, as the train takes them. There's no statement: the
audience names what the job hands over, by its digest, in the door's own
form (burrow's builds are `burrow-builds:v1:sha256:HEX`), and the door
checks what it's handed against that digest. An attestation's
`conary-attestation:v1` audience is refused, since its token counts only with
its statement. Unlike evidence, the token is used to sign in at the door, so
it has to be live: an `exp` not yet past and no `nbf` still to come, give or
take a minute. Rule 2's "the token's repo is the change's repo" becomes
one of the repos the door lists (`--repo`, once for each): anyone's repo can
call the signer workflow. `cn` prints the token's repository, its
visibility, event, ref and commit, the signer's commit and a self-hosted
job's runner, for the door's own rules (burrow's refuses a private repo's),
and exits 65 when the token doesn't hold.

## Service Producer Attestations

The machine can trust a proof, judgment or negative-run service's
Ed25519 key alongside CI attestations. Flow and train
use the same verifier. A plugin answer or a check's success alone grants
no permission. This implements the service-key path of security and
identity in [the Canon](https://github.com/FieldmouseWorks/burrow/blob/main/docs/CANON.md).

### Machine configuration

The machine supplies a JSON file of public keys:

```json
[
  {
    "name": "judgment-service",
    "key": "BASE64URL_ED25519_PUBLIC_KEY",
    "checks": ["conary/judgment"]
  }
]
```

`key` is the 32-byte public key encoded as unpadded base64url. Each key
belongs to exactly one producer. Multiple keys can name the same producer
while rotating keys. `checks` is a nonempty list of exact check names or
prefixes ending in `*`; `*` alone is refused. Unknown fields, invalid or
weak keys and duplicate keys are errors.

For [flow](https://github.com/FieldmouseWorks/burrow/blob/main/docs/CANON.md), set machine-owned
`evidence.producers` to that file's path. The existing CI signer and runner
configuration still applies to CI evidence. An omitted producers file
trusts no service; a configured file that is missing or invalid fails
closed. For flow, the configuration still loads, and only what needs a
producer's word stops: a PR whose decision needs a proof's or a required
check's state waits, its decision naming why the keys don't read (by kind,
never what the file holds), and starts no proof; the landing gate and the
train's step refuse; every other PR is decided as before, and the pass says
the cause once on stderr. Configuration is read for each pass or train
invocation. Removing
a key or its check scope prevents previously recorded service evidence
from counting again, without changing or deleting its ledger record.

Keep both the configuration and the signing service outside author control.
An authoring session, its sandbox and the code under test must not be able
to read the private key, replace the public-key configuration, or ask the
service to sign arbitrary statements. A producer name in an unsigned plugin
answer is no identity. Trust comes from the machine's key assignment and
check scope, not from a key supplied by a PR. Provisioning, storing and
isolating private keys is outside this change; no key is installed by
Conary. This interface uses plain files and Rust APIs and requires neither
burrow nor Nix.

### Signed statement v1

A service posts the following exact UTF-8 bytes as the reporting check run's
`output.text`, including the final newline:

```text
conary service v1
{"producer":"judgment-service","repository":"owner/repo","revision":{"base":null,"head":"COMMIT"},"tree":"TREE","check":"conary/judgment","definition":null,"result":"pass","log":{"sha256":"LOG_SHA256"}}
ed25519 PUBLIC_KEY SIGNATURE
```

The signature covers the header and the single JSON predicate line, each
ending in a newline. `PUBLIC_KEY` is the configured key; `SIGNATURE` is the
64-byte Ed25519 signature, also unpadded base64url. The verifier checks the
exact statement bytes rather than reserializing them. The library exports
`attest::service::{Statement, Revision, Log, sign}` to construct this format;
`Statement::text` returns the bytes for a service using another signer.
Unknown versions and predicate fields are refused, and `definition` is
always present, `null` included. Input is limited to
64 KiB. A service statement that fails verification never falls back to CI.

The signed producer must match the key's configured identity, and the key
must be trusted for the signed check. The check must match the reporting
check run's name, and `definition` the check's definition as the machine
selects it now: for a [flow proof](https://github.com/FieldmouseWorks/burrow/blob/main/docs/CANON.md), the
lowercase hexadecimal SHA-256 of its recipe's JSON as the flow settings
hold it (`{"Build":"…"}`, `{"Run":["…"]}` or `{"Job":"…"}`;
`flow::recipe_digest`), and `null` for every other check, the train's
gates and negatives included. A pass signed for a recipe the machine no
longer runs under that name proves nothing. A CI attestation names no
recipe, so a check the machine defines counts only from a service. Repository names compare without case; commits and trees
compare exactly. For a commit result, `base` is null, `head` is the tested
commit, `tree` is that commit's exact tree and `result` must be `pass`, with
a successful, completed check run: that is what the landing gate admits.
The flow's CI reader reads a [proof's](https://github.com/FieldmouseWorks/burrow/blob/main/docs/CANON.md) state
from the same statement, all of it but the tree: `pass` with a successful
run is the proof passing, and `fail` with a failed run is it failing. So a
producer publishes a proof's failure as it does a pass, with its signed
`fail` statement. An unsigned failed run of a proof's name, or one whose
statement doesn't hold, is no failure of the proof: the proof reads
pending, and is run. The log hash is a lowercase hexadecimal
SHA-256 digest. For a decision, it must equal the hash of the exact
[producer receipt](https://github.com/FieldmouseWorks/burrow/blob/main/docs/CANON.md) selected by flow. Ordinary
proof logs are bound by their signed digest; Conary does not download them.

For a negative run, `revision.base` and `revision.head` name the PR's merge
base and head. `tree` identifies the old code with the head's tests applied:
`fail` or `pass` requires a tree ID; `none` requires null. `fail` and `none`
have a successful check conclusion, while `pass` has a failure conclusion.
Only `fail` or `none` satisfies admission. A producer must report `none`
only when there are no new tests to run; a failure to run tests is no pass.

The verified statement, public key and signature are retained verbatim in
`Attest::Service` on the immutable evidence operation. They do not replace
conaryd's operation signature. A check run's output can be rewritten after
it is read, so the train never counts a kept service attestation in place
of the run's current output: each gate step verifies the statement the run
publishes then. Only a kept CI attestation stands in for a recheck, and
only for the very check run its token names while that run carries no
service statement. Train verification asks about the candidate's
own commit and tree, including R2 candidates: a PR-head statement cannot
prove a different candidate, and service evidence grants no person approval
or exemption from the train's trunk binding.

### Verification

`cargo test -p conary-flow service` exercises the shared verifier, simulated
flow and train. It accepts independent service evidence beside CI and
rejects altered results, logs, revisions and trees, wrong repositories,
checks and check definitions, rewritten or removed publications, unknown or author-held keys, malformed signatures, out-of-scope keys
and invalid configuration. It also checks receipt binding, negative results,
key removal and R2 candidate scope. The repository gate runs these tests.
