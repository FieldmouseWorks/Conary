# Executable plugins

This is the published **conary-plugin v5** contract (older work contracts are
accepted where they can enforce the request; see Versions). It is independent of
language, harness and engine. The Rust wire contract types, validation helpers
and conformance fixtures live in the publishable `conary-plugin` crate (with
no dependency on `conary-core`, `conary-flow` or `conary-github`); `conary_core::plugin`
re-exports them alongside the process runner. Flow integration and
engine-specific implementations are separate work. Plugin output alone is not
attested ledger evidence.

## Transport and negotiation

Conary starts an executable directly, without arguments or a shell. It writes
one UTF-8 JSON object to stdin, followed by a newline, then closes stdin.
The executable writes one UTF-8 JSON object to stdout and exits zero. Only
JSON whitespace may surround the object; extra objects or log text fail.
Stderr is the plugin's log, inherited by the runner, never parsed as an answer.
Both directions carry the contract string. `describe` is always sent, and
answered, with `"contract":"conary-plugin v1"`, so a plugin of any supported version
can answer it. Work requests and their answers carry the version negotiated
by describe (see Versions).
Each invocation is a fresh process; no shared process state is assumed.
Plugins must not require stdin or stdout to be a terminal or a pipe.

Before work, the runner sends:

```json
{"contract":"conary-plugin v1","kind":"describe"}
```

A complete response is:

```json
{"contract":"conary-plugin v1","by":{"engine":"example","session":null},"kind":"describe","versions":["conary-plugin v1","conary-plugin v2","conary-plugin v3","conary-plugin v4","conary-plugin v5"],"kinds":["review","fix","judge","proof"],"v2_kinds":["job"],"v4_kinds":["prepare"],"models":[],"capabilities":{"sandbox":"none","network":false,"devices":[],"mcp":false},"meters":[]}
```

`versions` must contain this contract string. `kinds` is a list of unique
supported kinds from the table below, a subset of the four v1 kinds: a v1
runner decodes it into an enum without `job` and would reject the whole
response otherwise. `v2_kinds` (default empty) lists the kinds beyond v1's,
currently only `job`; a v2 runner serves `kinds` plus `v2_kinds`, and a v1
runner ignores the field. `v4_kinds` (default empty) lists the kinds beyond
v3's, currently only `prepare`: an older runner refuses an unknown kind in
`v2_kinds`, so these have their own list, which it ignores. Together they are
nonempty. `job` in `kinds`, or in `v2_kinds` on a plugin that doesn't speak
v2, fails describe; so does `prepare` anywhere but `v4_kinds`, or on a plugin
that doesn't speak v4.
`by` is required on **every** response: `engine` is a nonblank stable name,
and `session` is a nonblank session identifier when available, otherwise
null or omitted. The engine must match describe; a work invocation may create
its own session. The runner requests only advertised kinds and accepts only
the kind it requested. A plugin returning an unadvertised kind fails.

All fields shown below are required unless explicitly optional. Enum strings
are case-sensitive. Unknown enum values fail. Plugins should send only the
specified fields; receivers need not accept unknown fields. Missing required
fields fail. Optional fields are identified below. Arrays may be empty unless
otherwise stated. Commit and tree names are full Git object IDs (40 or 64 hex
digits), not branch names. Repo is `owner/name`; PR and line are positive
integers. Paths are relative to the repository, separated by `/`, and name
something inside it: absolute paths, backslashes, NULs, paths that traverse
above the repository root, and paths naming only the root fail. Validation
is lexical, not a checkout symlink resolver. Lines are one-based.

## Work requests and answers

Each request has `contract`, `kind`, the execution fields below, and these
kind-specific fields. Each
response has `contract`, `by`, `kind`, and the listed answer fields.

| Kind | Request fields | Answer fields |
| --- | --- | --- |
| `review` | `repo`, `pr`, `base`, `head`, `author` | `findings`: array of findings, empty for none |
| `fix` | `repo`, `pr` (v4), `head`, `problems` | `result`: a pushed head, an inability reason, or (v4) unchanged; `answers` (v4): one for each finding |
| `judge` (v3) | `repo`, `pr` (v4), `head`, `against`, `author`, optional `reviewers` (identity array, default empty), `why` (v4), `context` (v4) | `verdict`: `pass`, `fail`, `owner` or `misdescribed`; `why`: nonblank explanation |
| `proof` | `repo`, `head` (v4), `tree`, `checks`: unique check names | `results`: exactly one result for every requested check; `head` (v4): the request's |
| `job` (v2) | `repo`, `workdir`, `prompt`; optional `model`, `effort` | `summary`: nonblank; `next`: how the job ends |
| `prepare` (v4) | `repo`, `head`, `tree`, `checks`: unique check names | `ready`, `slot`: booleans; `why`: nonblank |

A field marked v4 is sent only in a v4 request (see Versions). `pr` names the
PR the work is for: the fix pushes to its branch, and the judge seals its
verdict to it. A proof's `head` is the commit whose tree is `tree`: the
commit a proof producer signs and posts its check run on. It signs the
result it posts, a failure as a pass, in the run's output
([service producer attestations](ci-attestation.md#service-producer-attestations)): the flow reads a
proof's state only from a run whose statement holds, so an unsigned run of
a proof's name, a failed one included, is no result of the proof, and the
flow runs it.

`author` has the same shape as `by`: engine and optional session, supplied by
Conary from the head's authorship. `against` is a string describing the
policy or criteria the judgment must apply. A finding is:

```json
{"path":"src/lib.rs","line":12,"severity":"p1","text":"Explain the defect and its consequence"}
```

`misdescribed` is its own verdict, not a `fail` with a reason: it says the
change is sound but its description is wrong, and the flow hands that to a
different fix than failing code. This is the only vocabulary for a judge's
verdict; the flow writes and reads these same words in its markers, and no
others: a marker in any other word is no judgment.

Severity is `p0`, `p1`, `p2` or `p3`, highest first. Path and text must be
nonblank, and line must be positive. A fix problem is one of:

```json
{"kind":"finding","finding":{"path":"src/lib.rs","line":12,"severity":"p1","text":"Defect"}}
{"kind":"red_check","check":"gate","text":"Check output or a log reference"}
{"kind":"conflict","base":"1111111111111111111111111111111111111111","text":"Conflict details"}
```

A fix's `result` is one of:

```json
{"status":"pushed","head":"2222222222222222222222222222222222222222"}
{"status":"unable","why":"A nonblank reason no fix was pushed"}
{"status":"unchanged"}
```

`unchanged` (v4) says nothing needed a push: every finding is answered
without a change. A v4 fix answer also carries `answers`, required: exactly
one entry for each `finding` problem, in request order, and none for any
other problem. `problem` is that finding's zero-based index in `problems`,
so a missing, extra or reordered answer can't pass for another:

```json
{"kind":"fix","result":{"status":"unchanged"},"answers":[{"problem":0,"fixed":false,"reply":"Why the code stands as it is"}]}
```

`reply` is nonblank: what the flow posts on the finding. A `fixed` answer
needs a `pushed` result, so `unchanged` and `unable` carry none. An older
contract's fix answer carries neither `answers` nor `unchanged`.

The plugin owns its permitted checkout and push mechanism; this interface
neither supplies credentials nor authorizes an otherwise forbidden action.
A pushed result reports the actual head it pushed. An unable or unchanged
result is a valid answer, as are a judgment of fail or owner and a failed
proof.

A v4 judge request says why the flow asks, and what the judgment is on:

- `why` is a nonempty list of unique words, each one of `flow::decide`'s
  conditions for a judge. The vocabulary is closed: an unknown word fails.

  | Word | The flow asks because |
  | --- | --- |
  | `r2` | the change is classed R2 |
  | `author_engine` | the head's history names an engine `settings.judge_engines` lists, or can't be read in full |
  | `no_ci` | no CI reported on the head |
  | `asked` | someone asked for a judge |
  | `round_limit` | the review loop ended with findings open: at its round limit, after the stuck role, or on a disputed finding the flow lets block nothing |
  | `major_dependency` | a major dependency update, not from the dependency bot |
  | `changed` | the PR was retargeted or its description edited after its head was pushed, which the reviewer's word doesn't cover |
  | `started` | a judge already started on this head and base stays owed, and the reasons it was asked for weren't recorded |

- `context` is the flow's digest of the review findings and their answers
  that the judgment is on: 64 lowercase hex digits, computed by
  `conary_github::flow::judging_context` from what GitHub shows alone.
  Every finding the reviewer posts and every answer a fix gives is on
  GitHub, so a judge producer recomputes it over its own read of the PR:
  `conary_github::flow::Discussion::read`, then `Discussion::digests` to
  check a request's `context` (`read_judging_context` gives the digest
  alone). It is the sha256 of the compact JSON object
  `{"version","threads","reviews"}`, keys in
  the order shown throughout, `version` the digest's encoding, 2.
  `threads` has one entry
  per review thread on GitHub, in order of its id:
  `{"id","comments":[{"author","body"}]}`, its comments in order, `author`
  the account's numeric id (null for a deleted account, or one GitHub gives
  no id for) and `body` the text as it reads now. An id survives a rename,
  so renaming an account or App in the discussion asks for no new
  judgment. Whether a thread is resolved doesn't count. `reviews` has one
  entry per submitted review with a nonblank body that isn't an approval,
  in order of its id: `{"id","author","body"}`, as
  `conary_github::flow::review_bodies` keeps them.

  Requests and judgments from before encoding 2 carry encoding 1: the same
  JSON without `version`, each `author` the login. Such a judgment still
  counts for its own head while that digest matches, so it lapses when the
  head moves, the discussion changes, or any login in it changes.
  `Discussion::digests` takes either encoding. Upgrade judge producers no
  later than the flow: an older producer computes encoding 1 alone, so it
  cannot match a request on encoding 2.
- `against` stays the description being judged, and the verdict words
  don't change.

Each proof result has `check` (the requested name), `verdict` (`pass` or
`fail`) and a nonblank `why`. Results may be reordered, but none may be
missing, duplicated or added. A proof must run on the requested tree; a
plugin may not substitute another head or tree. A v4 proof answer names
the `head` it ran on, which must be the request's; an older one names none.
A later evidence consumer must independently verify tree binding and
producer attestation.

## The prepare kind

`prepare` (v4) is for proof plugins only: it readies a proof's inputs, such
as evaluating or building what the checks need, so that the proof itself
holds a scarce proof slot for as little as it can. A plugin advertising it
must also advertise `proof`, and, like `proof`, must declare no model.

```json
{"contract":"conary-plugin v4","kind":"prepare","repo":"owner/name","head":"2222222222222222222222222222222222222222","tree":"1111111111111111111111111111111111111111","checks":["gate"]}
{"contract":"conary-plugin v4","by":{"engine":"example","session":null},"execution":{"model":null,"effort":null,"context":{"kind":"fresh"}},"kind":"prepare","ready":true,"slot":false,"why":"Nothing to build ahead"}
```

`ready` says whether the inputs are ready; `slot` whether proving them needs
one of the scarce proof slots; `why` is nonblank. A prepare answer is never
a verdict: it carries no results, and an answer with any field beyond
these fails.

## Versions

The runner reads `versions` from describe and speaks the highest it knows:
`conary-plugin v5`, else v4, else v3, else v2, else v1. A v1 plugin cannot advertise
`job`, and only a v4 or later plugin can advertise `prepare`. V5 adds the
required `negotiated` snapshot on work; older requests omit it. Describe
keeps its v1 envelope and never carries the snapshot. A request in an older
contract leaves off the fields v4 added (a fix's and a judge's `pr`, a
judge's `why` and `context`, a proof's `head`), so a v1 to v3 plugin keeps
its wire. The runner checks those fields whichever contract it speaks.
Judges require v3, even when no execution choice is supplied: older contracts
cannot express the context boundary. Other legacy work retains its previous
behavior when no execution choice or continuation is requested.
A v2 or later plugin additionally declares what it
offers in its describe answer:

- `models`: array of `{"id","efforts":[...],"context_tokens","max_output_tokens"}`;
  the last two are optional (null) where the engine doesn't know them. Ids are
  nonblank and unique, and so are each model's efforts. Empty for a program.
- `capabilities` (required): `sandbox` (`none`, `brings` or `needs`),
  `network` (bool), `devices` (unique nonblank names, such as `kvm`) and `mcp`
  (bool).
- `meters`: unique nonblank names of the usage meters it can report.

These are machine-readable so a settings source can offer exactly the valid
models and efforts for a role, and check a role map against them. The runner
exposes them as `Plugin::offers()`.

**A proof is a program.** A `proof` plugin runs its checks deterministically;
a model never runs them. So a plugin that declares any model must not
advertise `proof`, and describe fails if it does.

## Execution choices and provenance

Every v3 or later work request has `execution`:

```json
{"choice":{"engine":"example","model":null,"effort":null},"context":{"kind":"fresh"}}
```

`choice` is optional (null). When present its engine must match the configured
plugin's describe identity, and its model/effort must be offered. Null model
and effort delegate to that plugin's declared runtime defaults; Conary has no
engine, model or effort fallback. Every v3 or later answer reports actual execution:

```json
{"model":null,"effort":null,"context":{"kind":"fresh"}}
```

This answer field is also called `execution`. A model plugin must name the
actual offered model; a program reports null. Any requested model/effort must
match the actual result. Missing provenance or a different context fails the
call. `by.engine` remains stable across negotiation and work; `by.session`
names the session that actually did the work. `Response::provenance()` bundles
these facts for an authenticated verdict. Identity and execution remain the
configured plugin's assertions; a runner cannot inspect an engine's memory.

## Negotiated identity and offers

Every v5 work request also has `negotiated`, copied from the describe answer
that the runner's handle accepted:

```json
{"by":{"engine":"example","session":null},"offers":{"models":[{"id":"fixture-model","efforts":["quick","deep"],"context_tokens":null,"max_output_tokens":null}],"capabilities":{"sandbox":"brings","network":true,"devices":[],"mcp":false},"meters":["session"]}}
```

`by` is describe's full identity, including its session when present.
`offers` contains describe's `models`, `capabilities` and `meters`, with the
same meanings and validation as above. These are the negotiated values,
not settings read again by the work process. V5 work requires both this
snapshot and `execution`; a missing or null one fails decoding. A choice
must match the snapshot's engine and offers.

The runner constructs this field from its handle and checks the answer
against that same snapshot. A forwarding plugin passes it through to its
producer, which holds the work to it before publishing or signing anything.
Rust producers can use `Negotiated::verify(requested_execution, provenance)`
for the same engine, choice, offers and context checks the runner uses.
Session independence (`Sessions::accept`) and kind-specific validation
remain separate checks. Describe's session need not match work's session.

A choice-less or partial request delegates only within these offers. If
runtime settings change, the producer must either execute a still-offered
choice or refuse before publication. Fully specified choices remain bound
to their exact model and effort as before. The snapshot is a trusted
caller's assertion, not an attestation or a grant of authority; authenticate
the forwarding connection independently.

## The job kind

A job is a general task outside the landing flow: the engine works on `prompt`
in `workdir` of `repo`. `workdir` is nonblank (a path on the plugin's host).
If `model` is set it must be one of the declared models, and `effort`, if set,
one of that model's efforts; an effort without a model fails. The runner
refuses a request that breaks this before starting the plugin. The answer's
`next` declares how the job ends, mirroring a job runner's endings:

```json
{"step":"await","url":"https://github.com/owner/name/pull/1"}
{"step":"ask","question":"Which one?","default":"The first","one_way":false}
{"step":"done"}
```

`await` needs a nonblank url; `ask` a nonblank question and default.
Conformance job: repo `conary-test/plugin-conformance`, workdir `.`, prompt
`fixture: finish`; return a nonblank summary and `done`.

## Independence and execution failures

The author/grader property concerns **independent sessions on any engine**.
Every initial judge uses `context: {"kind":"fresh"}`: no writer/reviewer
continuation, fork or shared context. A new process alone is insufficient.
A plugin must start an independent session and report a nonblank session ID.
Equal known writer/reviewer and judge session IDs are rejected across engines
as well as within one engine. The flow supplies known reviewer identities from
its validated completions. Even when an external writer/reviewer's ID is
unavailable, the plugin must honor the fresh-session request.

`Plugin::call` and flow workers always start fresh. A caller holding a plugin
handle may use `call_with` with `{"kind":"continue","session":"..."}`
only after that handle validated the judge's own result for the exact same
task. Another handle/job cannot import the session. Changed tasks cannot
continue it. `{"kind":"fork","session":"..."}` is refused for judges,
including their own sessions. The answer must report the requested context
and, on continuation, the same session. An initial call cannot reuse an
earlier judge session on that handle.

Judge eligibility requires exclusively judge context for that task. Nonjudge
work cannot continue or fork a known judge session, and its requested and
returned session IDs cannot later become fresh judges. Returned IDs are
recorded before answer validation, so an invalid answer does not erase the
context it used. If nonjudge work fails without a usable response or reports
no session, that handle cannot judge again: a new handle must start fresh.
Calls on one handle are serialized through execution and validation, so a
concurrent judge cannot use eligibility before nonjudge work has reported its
session or failure. Separate worker handles remain independent.

Reviews retain the previous author check: equal known sessions are refused
across engines; within the author's engine both sessions must be known and
distinct. Judges establish independence through the explicit fresh context
contract, including when authorship trailers cannot establish a trusted ID.
Engine identity is not a privileged allowlist.
Identity is the configured plugin's assertion, not a cryptographic
attestation; deployment must trust that plugin to report its identity.

The caller supplies a wall-clock deadline and maximum stdout response size
in bytes, applying separately to describe and every work invocation. The
runner polls the process and stdout size, and on a breach or cancellation
kills the executable's whole process group (it starts the executable as that
group's leader, so whatever the plugin started goes too) and reaps it. It
never parses more than the cap. File-backed stdio prevents
blocking on a plugin that doesn't consume its request or leaves a pipe open.
Size enforcement occurs at polling intervals; this is not a disk quota.
A deadline breach, size breach, nonzero exit (including a signal), malformed
JSON, wrong version, missing field, unexpected kind, invalid answer or
self-grading is a **plugin failure**, returned as an error, never a verdict.
The deadline covers process execution, not sandbox provisioning.

For a work invocation where the caller tracks machine-slot queuing (as flow
workers do), the runner sets `CONARY_PLUGIN_WAITING` (`WAITING_ENV`) to a
marker file path; `describe` never receives it. A plugin that queues for a
machine slot creates that file while waiting and removes it once it runs.
While the file exists, the runner pauses the active deadline clock and
accumulates the wait time without changing the wire contract; cancellation
and stdout size checks still run on every poll, and the runner removes any
leftover marker when the invocation ends. The wait is free only up to the
caller's cap on the total wait (`WaitWatch::cap`; a flow worker's is the
`proof_timeout` its job started with): a plugin still waiting when its wait
reaches the cap is ended there (`EXCEEDED_WAIT`), and the flow counts that
as the work reaching its deadline.

The marker is the producer's own report, so a producer must not pass
`CONARY_PLUGIN_WAITING` or the marker's path into the work it runs: unset
the variable in the environment of whatever it starts, and never hand that
work the path. Anything that can create the file stops its own deadline
clock, and the code under test could then keep its proof running, holding
its proof slot and hidden from the stall watch, until the cap.

The runner does not create a sandbox, constrain stderr, isolate descendants
or verify signatures. The deployment must provide the plugin's own sandbox
and resource limits. In particular, don't run an engine without its sandbox.

## Conformance

Build and run the copyable deterministic Rust example:

```console
cargo build -p conary-cli --bins
cn plugin check ./target/debug/conary-example-plugin
```

Use the built `target/debug/cn` if cn is not installed. Caller limits are
`--deadline-ms` (default 30000) and `--response-bytes` (default 1048576).
Success exits zero and prints `by` and the `checked` kinds as JSON. Failure
exits nonzero with its diagnostic on stderr. CI's workspace tests run this
command on the example and exercise broken executables for each failure.
The example source is `crates/conary-plugin/examples/plugin.rs`; its answers
are illustrative, never evidence about real code.

A conforming plugin recognizes the reserved repository
`conary-test/plugin-conformance` without network access, pushing or running
checks. These canned requests exercise every advertised kind:

- Review: PR 1, base forty `1` digits, head forty `2` digits. Return no findings.
- Fix: PR 1, head forty `2` digits; one `red_check` named `fixture`, with
  text `No writable repository is supplied`. Return unable with a nonblank
  reason (and, in v4, no answers).
- Fix (v4): as above, but one `finding` problem on `src/lib.rs` line 1,
  severity `p2`, text `fixture: answer without a change`. Return unchanged,
  answering it not fixed, with a nonblank reply.
- Judge: PR 1, head forty `2` digits, against `fixture: accept`, why
  `["asked"]`, context sixty-four `3` digits. Return pass with a nonblank
  reason.
- Proof: head forty `2` digits, tree forty `1` digits, checks `fixture-pass`
  and `fixture-fail`. Return pass and fail respectively, each with a
  nonblank reason, and in v4 the head.
- Job (v2): as above. Return `done`.
- Prepare (v4): head, tree and checks as the proof's. Return ready, needing
  no slot, with a nonblank reason.

Review and judge name author engine `conary-conformance-author`, session
`fixture-author`; the grader must be independent of that identity. The
runner's public `fixtures()` builds these same requests, each with the
oldest contract it's sent in: a plugin gets the fixtures of its advertised
kinds that its contract carries, in review, fix, judge, proof, job, prepare
order. A successful conformance run
checks the wire behavior and fixtures; it cannot prove a plugin's real-world
judgment quality, that a pushed head exists, or that a proof was executed.

Each fixture runs on an independent handle with fresh context. Known session
IDs remain excluded from judging across fixtures, while unavailable nonjudge
IDs do not retire a later fixture's handle. The calling handle's own session
history is unchanged. Version requirements, answer validation and fixture
semantics apply to every call as usual.


The example also recognizes `conary-test/flow-simulation` for the in-memory
flow tests: a head ending in `3` gets one finding, and a fix reports the
forty-digit head `4`, answering each finding fixed. The simulation host applies that push to its Hub;
the executable still performs no real writes. Its fixer and reviewer use
distinct known sessions, so the example exercises independence after a fix.

## Standalone reference plugins

Alongside the deterministic fixture-only template (`conary-example-plugin`),
Conary ships two distro-agnostic reference plugins built from the workspace with
plain Cargo (`cargo build --release --locked --bin conary-proof-plugin --bin conary-cmd-plugin`).
Both speak `conary-plugin v1` through `conary-plugin v5`, recognize
`conary-test/plugin-conformance` without configuration or external side effects
so `cn plugin check` validates them immediately, strip `CONARY_PLUGIN_WAITING`
from every child process, and fail closed on unconfigured repositories or
invalid answers. See
[`docs/standalone.md#two-tier-standalone-model`](standalone.md#two-tier-standalone-model)
for how they fit into Tier 1 vs Tier 2 standalone deployments.

### `conary-proof-plugin` (`proof` and `prepare`)

Runs user-configured shell commands against a local Git checkout, advertising
`kinds: ["proof"]`, `v4_kinds: ["prepare"]`, and `models: []`.

Set `CONARY_PROOF_CONFIG` to a JSON file (`deny_unknown_fields`):

```json
{
  "engine": "conary-proof",
  "shell": "/bin/sh",
  "repos": {
    "owner/name": {
      "checkout": "/var/lib/conary/checkouts/owner-name",
      "fetch": false,
      "checks": {
        "test": "cargo test --workspace --locked",
        "lint": "cargo clippy --workspace --all-targets --locked -- -D warnings",
        "integration": {
          "command": "cargo test --test integration",
          "network": true
        }
      }
    }
  }
}
```

- Each entry in `checks` is either a shell command string (offline by default,
  `network: false`) or an object `{"command": "...", "network": true|false}`.
  `describe` advertises `capabilities.network: true` whenever any configured
  repository sets `"fetch": true` or any configured check sets `"network": true`,
  and `false` otherwise.

- `prepare` verifies that `head` is present in `checkout` (fetching `origin`
  only if `"fetch": true`) and that `head^{tree}` equals the requested `tree`,
  returning `ready: false` if the commit is absent and failing closed on a tree
  mismatch.
- `proof` verifies tree binding, runs each requested check in its own fresh
  isolated temporary detached worktree of the exact requested commit/tree
  (never modifying the operator's working tree and never leaking edits or
  untracked files between checks), sets `CONARY_REPO`, `CONARY_HEAD`,
  `CONARY_TREE`, and `CONARY_CHECK` while removing `CONARY_PLUGIN_WAITING`, and
  cleans up each worktree on exit.
- **Attestation:** `conary-proof-plugin` reports `conary-plugin v5` results,
  which alone are not attested ledger evidence. For `conaryd`'s landing flow to
  count a proof as evidence, a trusted producer must still sign and publish the
  attested check run ([`docs/ci-attestation.md#service-producer-attestations`](ci-attestation.md#service-producer-attestations)).

### `conary-cmd-plugin` (`review`, `fix`, `judge`, and optional `job`)

Delegates `review`, `fix`, `judge`, and optionally `job` to user-configured
commands while enforcing the `conary-plugin v5` wire contract, `negotiated`
provenance verification, and independent judge/review sessions.

Configure it either with `CONARY_CMD_PLUGIN_CONFIG` pointing to a JSON file
(`deny_unknown_fields`):

```json
{
  "engine": "conary-cmd",
  "models": [],
  "capabilities": {"sandbox": "needs", "network": false, "devices": [], "mcp": false},
  "meters": [],
  "commands": {
    "review": ["/usr/local/lib/conary/my-review"],
    "fix": ["/usr/local/lib/conary/my-fix"],
    "judge": ["/usr/local/lib/conary/my-judge"]
  }
}
```

or via per-kind shell command environment variables (`CONARY_CMD_REVIEW`,
`CONARY_CMD_FIX`, `CONARY_CMD_JUDGE`, `CONARY_CMD_JOB`). Use
`CONARY_CMD_PLUGIN_CONFIG` with `"capabilities": {"network": true, ...}` when
any wrapped command needs network access (the environment-variable shortcuts
default to `network: false`). When no commands are
configured, `describe` advertises `["review", "fix", "judge"]` so
`cn plugin check` validates conformance out of the box, while any real
repository request fails closed.

For each real work invocation, `conary-cmd-plugin`:

1. Writes the incoming `conary-plugin` JSON request to the wrapped command's
   stdin (file-backed) and sets `CONARY_PLUGIN_KIND`, `CONARY_PLUGIN_CONTRACT`,
   `CONARY_PLUGIN_REPO`, `CONARY_PLUGIN_SESSION` (a fresh unique session ID, or
   the continuation session), and optional `CONARY_PLUGIN_MODEL` /
   `CONARY_PLUGIN_EFFORT`, while removing `CONARY_PLUGIN_WAITING`.
2. Reads one JSON answer object from the wrapped command's stdout (matching the
   requested kind's answer fields, with optional `"session"`, `"model"`, and
   `"effort"` fields; `"kind"` defaults to the requested kind if omitted and is
   rejected if it disagrees). When `models` are offered and the request does
   not select one, the wrapped command must report its actual `"model"` (it is
   never inferred from the offered list). For requests using
   `context: {"kind": "continue", "session": "..."}`, omitting `"session"`
   preserves the requested continuation session, and reporting a different
   `"session"` fails closed.
3. Verifies session independence (rejecting any author/reviewer session reuse)
   and `Negotiated::verify` before writing the `conary-plugin` response.

## Crate versioning and publishing

`crates/conary-plugin` is published independently (`publish = true`) so plugins
and external callers can depend on a versioned contract crate instead of a
`conary-core` git revision. It depends only on `serde` and `serde_json`
(with an optional `schemars` feature for JSON Schema generation) and never
depends on `conary-core`, `conary-flow` or `conary-github`.

Its SemVer version tracks this wire contract:

- **Major (`N.0.0`)** matches the highest wire contract `conary-plugin vN`
  (e.g. `5.x.y` for `conary-plugin v5`). Adding a new wire contract `vN` or
  making any SemVer-breaking Rust API change bumps the major version; a test
  in `crates/conary-plugin/tests/contract.rs` holds `CARGO_PKG_VERSION_MAJOR`
  to `version(CONTRACT)`.
- **Minor (`N.x.0`)** is for backwards-compatible Rust API additions within the
  same wire contract `vN`.
- **Patch (`N.x.y`)** is for bug fixes that preserve both the wire format and
  the public Rust API.

Release checklist (from a clean checkout of `main` with a crates.io token):

```console
cargo test -p conary-plugin --no-default-features
cargo test -p conary-plugin --all-features
cargo package -p conary-plugin --list
cargo publish -p conary-plugin --dry-run
git tag -s conary-plugin-v5.0.0 -m "conary-plugin v5.0.0"
git push origin conary-plugin-v5.0.0
cargo publish -p conary-plugin
```
