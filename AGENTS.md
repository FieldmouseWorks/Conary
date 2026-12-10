# AGENTS.md

Conary is the ledger and landing engine for code that agents write, on top of
git and GitHub: every change carries its intent and proof, lands when the proof
is green, and can always be undone. [The Canon](https://github.com/FieldmouseWorks/burrow/blob/main/docs/CANON.md) is
the spec: the platform's architecture, the roadmap, and the rules for switching
a repository's pipeline. Where the rest lives:

- [README](README.md): what it does today, and building it with plain cargo.
- [docs/standalone.md](docs/standalone.md): standalone Linux installation,
  release packaging, sample `packaging/systemd/conaryd.service`, and GitHub
  App permissions.
- [docs/ci-attestation.md](docs/ci-attestation.md): how CI and services
  attest evidence, and the negative runs. Its path is the attestations'
  predicate type (`#v1`, `#negative-v1`): never move it.
- [docs/plugins.md](docs/plugins.md): the executable plugin contract.
- [docs/gate-reuse.md](docs/gate-reuse.md): the gate-reuse lookup's side of
  `burrow-gate-reuse/v1`, `cn gate-reuse covers`, and running it.
- [docs/lessons.toml](docs/lessons.toml): the lessons register, compiled into
  `conary-core`'s tests: never move it.

`cn flow pause OWNER/REPO --reason TEXT` (`--all`: the machine; pass `--data` / `--events-config` or `CONARY_DATA` / `CONARY_EVENTS_CONFIG` to target `conaryd`'s `data`) stops landing at once and needs no conaryd, GitHub, build or deploy; `cn flow resume` lifts it. A red
default branch's repair goes on a branch starting with the flow's
`red_fix_branch` setting, `conary/red-` unless the machine sets another.

<!-- house:rules v1 begin. Copied from FieldmouseWorks/burrow house/rules.md, verbatim. Change it there, not here: burrow's house sync rewrites everything between these markers. -->
## House rules

Repo-specific sections add to these and win where they are more specific.

- Fix root causes, not symptoms: avoid shims, silent fallbacks, or untracked half-migrations, and delete replaced paths in the same change.
- Extend existing shared code and docs instead of duplicating them; link to a fact's single home rather than restating it.
- Prefer making mistakes impossible in code, types, tests, or checks over adding more prose rules.
- Report only checks you actually ran and their results; keep local and CI results separate. New checks should be proven to fail on the bug they target.
- Keep going on authorized work without re-asking for what was already asked.
- Never commit secrets, tokens, personal data, or anything listed under this file's `Private` section.
- Use `Closes #N` only when an issue is fully done; otherwise `Refs #N`.

Preferences enforced by CI's house check (if a PR needs an exception, CI will ask for the matching `Why ...:` line in the PR body):
- Rust by default for durable tools, scripts, and services unless the platform picks the language.
- Event-driven over timers/cron; keep code files modular (1,000 non-test lines backstop) and `AGENTS.md` concise as a map (100 own lines backstop).
- No model names in tracked files.

### Commits

Use `area: plain sentence` (lowercase after the colon, no trailing period, no `feat:`/`fix:`). PR titles use the same format. Keep the machine's git identity so commits stay verified.
<!-- house:rules end -->

## Build and test

Plain Cargo is the primary standalone build and check path, using the toolchain
`rust-toolchain.toml` pins and matching `.github/workflows/cargo.yml`
([README](README.md#building)):

    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets --locked -- -D warnings
    cargo test --workspace --locked
    cargo build --release --locked --bin cn --bin conaryd --bin conary-mcp

`flake.nix` is an optional standalone Nix packaging and dev-shell wrapper
(`nix develop`, `nix build`, `nix flake check`) that also backs the existing
attested gate in `.github/workflows/flake.yml`. Beside them,
`.github/workflows/house.yml` holds each PR to the house rules a machine can
read, its title and body included.

All logic lives in the libraries, `conary-plugin`, `conary-core`,
`conary-flow` (the landing flow, train, undo and attestation, with no HTTP
client) and `conary-github` (its GitHub side, over HTTP); conaryd, the MCP
server and the `cn` CLI stay thin layers over them.

Nix is never something the code needs. Paths, the socket, keys and the service
manager are configuration the binary reads, so a systemd unit, a Nix module or
another distro's package is a small wrapper.

<!-- house:prs v1 begin. Copied from FieldmouseWorks/burrow house/prs.md, verbatim. Change it there, not here: burrow's house sync rewrites everything between these markers. -->
## Pull requests

- One task, one PR: finish the task and open one ready-for-review PR (never draft, no stacks). Pipeline or rule changes land in their own PR first.
- Leave merging to `conaryd`: once review is clean, all threads are resolved, and CI is green, it merges automatically. Answer every finding, push fixes or explain why not, and resolve the thread.
- Nothing repairs a red default branch on its own yet: fix it from `autoland/red-<commit>`, in a PR of its own.
<!-- house:prs end -->

## Code Review Rules

<!-- house:review v1 begin. Copied from FieldmouseWorks/burrow house/review.md, verbatim. Change it there, not here: burrow's house sync rewrites everything between these markers. -->
For reviewers, the review bot included. Flag as P1:

- a change that makes a check pass without fixing the thing it checks
- tests or checks weakened, skipped or deleted to get green
- secrets, tokens or personal data in the diff or the logs it adds
- behavior changed beyond what the PR says it does
<!-- house:review end -->
- an op log entry, revision or evidence record that can be rewritten or
  deleted: undo is always a new operation, never a removal
- a change ID that can change after creation or that its author chooses, or a
  revision ID that isn't the hash of its base and head commits
- a change's class set or lowered by its author, rather than by policy (the
  author may only raise it)
- trunk moving by any path other than a `land` operation, or an `outside` op
  treated as anything but a violation for the owner; an R2 change landing
  without a passing judgment (or a person when the judge asks for one)
- evidence counted when it was produced inside the authoring session's
  sandbox or lacks its producer's attestation (conaryd's signature on the op
  doesn't count); a new test accepted without a failing `negative` result
- evidence counted for a tree it didn't run on: evidence proves the tree it
  ran on and may count only for a landing with that exact tree, with the
  check's identity, definition and attestation intact; tree equality alone
  never carries a review or judgment; an R2 change lands only on evidence
  for the exact candidate tree and trunk binding
- a ledger note carrying prompt text, or anything the repo's own rules keep
  out of its history
