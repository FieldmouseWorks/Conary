# Gate reuse

Whether CI already attested a pass of a gate on exactly a tree, so a push of
that tree under another commit needn't run the gate again: main's push of
the tree a train candidate passed on builds nothing. [The
Canon](https://github.com/FieldmouseWorks/burrow/blob/main/docs/CANON.md)
puts it in Conary (S1, "Host update and gate reuse"). burrow's
`flake-check.yml` asks before a push to the default branch builds anything,
under the contract `burrow-gate-reuse/v1`: burrow's
[`crates/burrow-flake-check/README.md`, "Reusing an attested pass"](https://github.com/FieldmouseWorks/burrow/blob/main/crates/burrow-flake-check/README.md#reusing-an-attested-pass)
defines the requester's side, the gate identity it sends, its token and how
it reads the answer. This page is Conary's side: what the lookup accepts,
what it counts as a hit, the same question asked locally, and how a machine
runs it.

The rules and the configuration's options are `conary-flow`'s
[`reuse`](../crates/conary-flow/src/reuse.rs) (the local question's in
[`reuse/covers.rs`](../crates/conary-flow/src/reuse/covers.rs)); reading the
configuration file again at each lookup, and GitHub through its REST client
with the file's tokens, is `conary-github`'s
[`reuse`](../crates/conary-github/src/reuse.rs). conaryd's
[listener](../crates/conaryd/src/reuse.rs) serves it over HTTP, and
[`cn gate-reuse covers`](../crates/cn/src/reuse.rs) asks it locally.

## The request and the answer

**Transport.** One `POST` per connection, `HTTP/1.1`, at any path, answered
with `Connection: close`. Its head takes at most 16 KiB and its body at most
64 KiB, and the whole request has 5 seconds to arrive, stalling no more than
3 at a time. conaryd answers at most 16 requests at once and closes a
connection past that unanswered. A request that doesn't read as one gets its
status alone, with no body: 401 for a method other than `POST`, 431 for a
head too long, 413 for a body too long, 408 for a request too slow, 400 for
anything else that isn't HTTP.

**The request** carries `Authorization: Bearer <token>` and a body of one
JSON object with exactly these keys, any other refused:

- `contract`: `burrow-gate-reuse/v1`.
- `repository`: `OWNER/NAME`, a repository the machine answers for.
- `commit` and `tree`: the push, and the tree it holds, each a full
  lowercase 40-character object id.
- `gate`: the gate identity burrow's README defines. Its `workflow` has to
  name a `repository`, `file`, `commit` and `tree` (the last two full object
  ids), and its `inputs.build-skip`, if any, has to be a list of names.

The query digest is the SHA-256 of the body's exact bytes, in lowercase hex.

**Refusals** come with `{"contract":"burrow-gate-reuse/v1","error":WHY}`:

- 400: the body doesn't read (not that JSON object, another contract, an
  id that isn't one, a repository that isn't `OWNER/NAME`, a gate that
  doesn't read).
- 403: a repository the machine doesn't answer for.
- 401: no bearer token, or one that fails [rule 1](#whats-a-hit).
- 503: GitHub's signing keys can't be read, so the requester can't be
  checked; or the machine's configuration doesn't read (its reason goes to
  conaryd's log, never to the requester).

**The answer** to every other request is HTTP 200 with one JSON object:
`contract`, `query` (the digest), and `evidence`: `hit` with the `run` whose
attestation it is, or `miss` or `unknown` with its `why`. burrow builds
nothing only on a `hit` it read whole, for its own query, naming a run of
its repository; anything else runs the whole gate.

## What's a hit

The answer is `hit` only when all of these hold, for one check run:

1. **The requester is the job asking.** Its token is a GitHub Actions OIDC
   token GitHub signed, from the issuer
   `https://token.actions.githubusercontent.com`, whose one audience is
   `burrow-gate-reuse:v1:sha256:` and the query digest, whose `repository`
   is the request's, whose `sha` is the request's commit, and whose
   `job_workflow_ref` and `job_workflow_sha` are the workflow the gate names
   (`REPOSITORY/FILE@`), at the commit it names. It hasn't expired, and
   isn't for later, with 60 seconds' leeway either way. Otherwise the
   request is refused (401), and the gate runs.
2. **The tree is the push's.** GitHub says the request's commit holds the
   request's tree, and the gate's workflow commit holds the workflow tree
   the gate names. Otherwise the lookup can't tell (`unknown`).
3. **The verdict is the tree's.** The gate's `source` is `tree`: burrow
   evaluated a checkout of the tree alone, so equal trees are the whole
   match for what it checked. Any other gate is a miss, asked first.
4. **CI attested a pass of it, as the train counts one.** The check run
   concluded `success`, and its job's attestation holds under every rule of
   [Checking one](ci-attestation.md#checking-one): GitHub's signature, the
   signer workflow the machine names (`signer`) at a commit on its default
   branch, a runner GitHub hosts or one started fresh for the job (`fresh`),
   the statement's digest as the token's audience, and the token naming
   this check run. Its statement says `pass` on exactly the request's tree,
   as a push of the check run's commit (`conary commit v1`) or as a PR
   revision whose head is that commit (`conary revision v1`, which ran on
   the head's merge with the base branch). An attestation whose artifact
   has expired is gone, so it is no evidence. A service's statement never
   makes one: only CI's own attestation says a gate passed on a tree.
5. **It's the same gate.** Its predicate's `gate` names the signer workflow
   at the commit its token names, that commit holds the workflow tree the
   gate says, and the gate equals the request's in everything but
   `workflow.commit`: the same workflow files (their tree), source and
   inputs. A changed workflow has another tree, so it never reuses an old
   pass. An attestation from before workflows named their gate is a miss.
6. **It skipped nothing this gate builds.** Each check its predicate says
   it skipped is one the request's gate skips too (`inputs.build-skip`).

The answer names that check run's job,
`{server}/{repository}/actions/runs/{run}/job/{job}`: the run that built
and attested the pass. A push that reused a pass attests nothing, so it
never answers a later request in its place.

**Where it looks.** The check runs that passed on: the head of each PR
GitHub links the push to (the PR it landed, whose last run checked its merge
with trunk), each candidate in the repository's train whose tree the ledger
says is the request's, newest first, and the push itself (an earlier attempt
of its own run). It reads at most 32 passed check runs for one answer; past
that it says `unknown`.

**Miss and unknown.** `miss` means nothing it read is such a pass, and says
why in `why`. `unknown` means it couldn't tell: GitHub didn't answer one of
its reads, the ledger couldn't be read, the request's tree isn't its
commit's, or there was more to read than one answer reads. burrow runs the
whole gate on either, and marks its lookup degraded (`degraded/gate-reuse`)
on anything but a hit or a miss.

**What it never does.** It records nothing: an answer is neither evidence
nor an op, so every record stays on the revision or candidate that produced
it, as it was. Reuse skips only a push's gate run. It never stands in for a
`negative` record, a review or a judgment, and an R2 change still lands only
on its train candidate's own evidence.

**Limits.** A PR's own run of the workflow it changes signs nothing that
counts (rule 2 of [Checking one](ci-attestation.md#checking-one)), and
neither does a run of the signer at a PR's merge. So in the signer's own
repository, where PRs run the workflow from the PR, only pushes' and train
candidates' passes can be hits.

## Asking locally

A process on the machine asks for itself, with no request and no token: a
deploy step that may trust what the merge train already gated on the tree it
deploys, rather than build those checks again (FieldmouseWorks/Conary#707;
the Canon's "Host update and gate reuse").

    cn gate-reuse covers --config PATH --ledger DIR \
      --repo OWNER/NAME --commit C --tree T --checks a,b,...

`--config` (`CONARY_GATE_REUSE_CONFIG`) is the [configuration](#running-it)
conaryd's lookup reads, so the two trust the same `signer` and `fresh`
runners and read GitHub with the same `token_command`: one verifier.
`--ledger` (`CONARY_LEDGER`) is conaryd's ledger; without it `cn` reads the
caller's own default. It reads the ledger, verified against its public key,
through its [index](standalone.md#the-ledger-index) (`--index-dir`), which
it builds or catches up where it may write it, and reads the log whole where
it can't. It writes nothing else, records nothing for the asker, and may run
beside conaryd.

It prints one line of JSON and exits 0, whatever the answer:
`{"evidence":"hit","run":URL}`, or `miss` or `unknown` with its `why`.
Arguments that don't read (a commit or tree that isn't a full lowercase
object id, a repository that isn't `OWNER/NAME`, an empty or padded check
name) exit 2 and print nothing on stdout.

**What's a hit.** One check run's pass, found where [the
lookup](#whats-a-hit) looks, under its rules 2, 3, 4 and 6 and the same
code, but for these differences:

- Rule 1 is gone: nobody asks over the network.
- Rule 2 needs only that GitHub says `C` holds `T`. When GitHub answers that
  `C` holds another tree, or that it has no commit `C` (404), that's a
  `miss`, each with its own `why`: a caller asking about its own commit gets
  a definite no, where the lookup can't tell a remote requester's claim
  from a lie. Only GitHub not answering leaves it `unknown`.
- Rule 3 reads the attested gate's `source`, since there's no request gate.
- Rule 5, "the same gate", becomes "this pass covers these checks". The
  predicate's `checks` (burrow's gate writes it, FieldmouseWorks/burrow#1691)
  names every check the gate evaluated, built, cached or skipped. Each named
  check must be there, and none in its `skipped` or its gate's
  `inputs.build-skip`. A predicate without `checks` says nothing of what it
  ran, so it covers nothing. The gate's own integrity still holds: it names
  the signer at the commit its token names, and that commit holds the
  workflow tree it says.
- One pass covers every named check, or it's a miss: two passes, each
  covering some, never add up.

`checks` is no part of the gate's identity: the lookup over HTTP matches a
pass whose predicate carries it as one without it.

**What it trusts.** The ledger only says where to look. A candidate it
names is read on GitHub like any other commit, so a ledger that lies can
hide a hit and never make one. GitHub not answering, a ledger that doesn't
read, a configuration that doesn't read, or a repository it doesn't name is
`unknown`. Every hit rests on GitHub's signature, verified again.

## Running it

conaryd serves the lookup when it's given `--gate-reuse-config PATH`
(`CONARY_GATE_REUSE_CONFIG`), in place of the ledger's socket, in a unit of
its own ([standalone.md](standalone.md#initial-setup), "Optional
listeners"). The file is the machine's own JSON, whose unknown fields are
refused:

```json
{
  "listen": "127.0.0.1:8091",
  "repos": ["example/project"],
  "token_command": "/usr/local/bin/conary-token",
  "signer": "example/ci/.github/workflows/gate.yml",
  "fresh": null,
  "api": "https://api.github.com",
  "server": "https://github.com"
}
```

- `listen`: the HTTP address. Put TLS termination in front of it: burrow
  asks over https unless the lookup is on the runner's own machine.
- `repos`: the repositories it answers for, as `OWNER/NAME`.
- `token_command`: prints a repository's GitHub token, as `cn`'s does, run
  without a shell. Its arguments may carry a credential, so its value is
  never printed. It reads check runs, Actions jobs and artifacts, commits
  and PRs ([the permissions](standalone.md#endpoint-to-permission-audit)).
- `signer`: the workflow whose attestations count, as for the train
  (`CONARY_SIGNER_WORKFLOW`), `OWNER/REPO/.github/workflows/FILE`.
- `fresh`: what the names of self-hosted runners started fresh for one job
  start with, as for the train (`CONARY_FRESH_RUNNERS`); `null` counts
  GitHub's hosted runners alone.
- `api` and `server`: GitHub's API root and web root, github.com's when left
  out.

conaryd reads the file again at each lookup, so a change to any option but
`listen` takes effect at the next one. `listen` keeps the address conaryd
bound as it started: a change to it is logged once, by its name, as waiting
for a restart. While the file doesn't read (a `signer` or a repository that
doesn't parse included), every lookup is refused with 503, its reason in
conaryd's log, never its values, and the gate runs; conaryd doesn't start
on one. `cn flow settings --schema` prints each option's schema under
`gate_reuse`, and `cn flow settings --gate-reuse-config PATH` lists a file's
effective options, the ones that wait for a restart apart.

It reads conaryd's ledger (`--ledger`, `CONARY_LEDGER`) through its index
for the trains' candidates. Without the option, no listener starts. A
caller's workflow names the lookup's external URL as its
`gate-reuse-lookup`, with `gate-reuse` on, as this repository's
[`flake.yml`](../.github/workflows/flake.yml) does.
