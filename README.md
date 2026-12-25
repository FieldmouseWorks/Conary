# Conary

The signed provenance ledger for code that agents write, on top of git and
GitHub.

## Why it exists

Code review, approvals, merge queues and release freezes all assume two
things: writing a change is slow, and undoing one is expensive. A bad change
cost days to write and days to unwind, so it was worth stopping everything to
check it first. With agents writing the code, a change takes minutes, and so
does a revert. Most of those gates now cost more than the mistakes they catch.

What lets them go is undo you can trust, and undo needs a record git doesn't
keep. git knows what changed. It doesn't know why, which agent session made
the change, what checked it, or whether that check ran somewhere the agent
couldn't touch. Without that, "undo everything that session did, across four
repos" is an afternoon of `git revert` by hand, and "is this green check real"
is a guess.

Conary keeps that record and builds on it:

- **Every change has a why.** Each pull request becomes a change with its
  intent (the task, a summary), its author and session, its class, every head
  it was pushed at, the evidence it landed on, and the landing itself. The
  record is an append-only, signed op log, anchored on GitHub so a log that
  loses entries is refused.
- **`why` works from anywhere.** Ask why a line looks the way it does and get
  the change, its task, its session and its evidence. A fresh clone with no
  access to the ledger answers from git notes on the landed commits.
- **Evidence has to mean something.** Agents don't grade their own work: a
  result counts only when it came from outside the authoring session and its
  producer vouches for it. A new test has to fail on the old code. Evidence
  names the exact tree it ran on, and never stands in for another.
- **Changes record their provenance and evidence.** Each candidate check
  names the tree it ran on and attests its result.
- **Anything can be undone.** One change, every change one agent session
  landed, or everything since a point in time. An undo is always a new
  change; nothing is rewritten.
- **Only what undo can't fix waits for a person.** Leaked secrets, dropped
  data and the owner's own decisions (class R2) still need someone to say
  yes. Everything else lands on evidence.

Conary isn't a new version control system. Agents keep cloning, committing
and pushing with plain git, and trunk is the default branch on GitHub. An
early draft planned a VCS of its own; that's parked until something turns up
that can't be built on git, with the case written down. Nor does it run
builds or tests: CI and other runners produce evidence, and Conary records
it.

The design, the platform it runs in and what's parked and why live in
[the Canon](docs/CANON.md).

## Where it stands

Conary provides the signed ledger (`cn init`/`sync`/`ingest`/`backfill`/`verify`),
`cn why` (including from `refs/notes/conary` in a fresh clone), `cn search`,
`cn class`, `cn policy`, `cn gate`, `cn undo`, and `cn attest`.

Details of standalone Linux setup live in [docs/standalone.md](docs/standalone.md),
and the zero-daemon GitHub PR merge gate, exact-tree autonomous landing, and
closed-loop red-trunk rollback live in [docs/gate.md](docs/gate.md).

## Trying it

Conary records its own PRs, so this repository is the quickest look. With a
full clone and cargo:

    git clone https://github.com/FieldmouseWorks/Conary && cd Conary
    cargo run --release -p conary-cli -- why --human crates/conary-core/src/why.rs:1

`cn why` fetches the notes from `origin` and names the PR that last touched
that line, what it was for, who made it and what it landed on. After that,
`git log --notes=conary` shows every landed commit's note.

## Using it

`cn` keeps the ledger in `$XDG_STATE_HOME/conary` (or `--ledger`) and reads
GitHub with `GH_TOKEN`, or with each repository's own token from a command
(`CONARY_TOKEN_COMMAND`), as a GitHub App's are: one owner's each. The ledger
is anchored at a ref in the repository `CONARY_ANCHOR_REPO` names (the token
writes it): `cn init` sets it up once, and every write moves it on, so a log
that loses ops is refused. It prints JSON; add `--human` for people.

An account the machine trusts on the command line (`LOGIN:ID`) is matched by its
numeric id alone: the login is a label, so renaming an App changes only that label. An
account's id is `gh api users/LOGIN --jq .id` (an App's bot is
`users/SLUG%5Bbot%5D`, whose id is the App's `accountId`, not its App id).

    cn init
    cn backfill FieldmouseWorks/burrow
    cn ingest FieldmouseWorks/burrow 61
    cn sync FieldmouseWorks/burrow owner/repo    # a line per repository; `cn sync --help`
    cn sync --init-if-missing --owner FieldmouseWorks    # discover and sync an owner's repos
    cn log --human
    cn why -C ~/src/burrow flake.nix:1 --human
    cn at 1762300800000 log --human    # as the ledger stood then (ms since the epoch)
    cn verify    # the log against the anchor on GitHub; --full, all of its history
    cn ledger segments --human    # the log's sealed segments (docs/standalone.md)

By default, direct GitHub PR merges onto trunk land without a steward status
gate; passing `--own-context` and `--reviewer` enforces steward settlement on
those contexts and keeps unsettled merges outside. `--review-author` and
`--review-adapter` record external reviewer posts (unattested).

Each write also brings the repository's notes up to date, and `cn why` in a
clone with no ledger beside it answers from them.

`cn class` says what a PR's class is at a head, and whether it's
documentation only, so needs green CI and no review round
([class](docs/CANON.md#5-class-policy)). The policy is a JSON file
(`CONARY_POLICY`) the machine gives it. The PR's labels can only raise
it: `r2` makes it R2, and `review` asks for a review round, and a raise
stays once it's recorded. The class is recorded once per revision,
policy and labels, so asking again costs no more than reading the PR.

    cn class owner/repo 174 --head <sha> --human

`cn policy FILE` checks a policy file the way `cn class` reads it, refusing
a key it doesn't know, so a machine that checks its file when it builds it
can't pair a newer policy with an older cn.

`cn gate` evaluates a PR's risk class, exact-tree attested CI and negative-run
evidence, and R2 judgments/approvals directly from GitHub with no daemon or
local ledger ([docs/gate.md](docs/gate.md)):

    cn gate owner/repo 174 --repo-dir . --signer-workflow FieldmouseWorks/Conary/.github/workflows/attest.yml --human

`cn undo` opens the PR that reverts a landed change and records it as the
change's undo ([undo](docs/CANON.md#8-undo)); by session or time, one PR
per repo reverts each change, newest first. A revert that conflicts with
what came after it opens all the same, for its conflict to be resolved.
Every request needs `--reason`: a nonblank operational explanation, kept
on the undo operation and at the start of its PR body. For a red run, give
the run's URL, failing checks and first error line. Reasons enter permanent
history: never include secrets, personal data or prompt text.

    cn undo owner/repo#174 --reason 'Red run https://github.com/owner/repo/actions/runs/123: check / check failed; error: build failed'
    cn undo --actor https://claude.ai/code/session_01... --reason 'The session deployed the wrong configuration'
    cn undo --since 1793750400000 --repo owner/repo --reason 'Deployments since this time broke the health check'

`cn attest` is a CI job's side of the same evidence: it writes a gate's or
a negative run's attestation in [the format](docs/ci-attestation.md), and
with `--sign` signs it with the job's own OIDC token (the job needs
`id-token: write`).

    cn attest revision <base> <head> --result pass --tree <tree> \
      --log flake.log --log-artifact flake-log-<uuid> --out "$RUNNER_TEMP/conary" --sign

`cn attest job --audience AUDIENCE --repo OWNER/NAME` is a door's side: whether a job's own
token, on stdin, may hand the machine something
([a job's own token](docs/ci-attestation.md#a-jobs-own-token)).

`cn --help` and each command's `--help` list the rest, environment variables
included.

`conaryd` serves the same ledger over a Unix socket, as JSON-RPC, for
anything on the box, and `conary-mcp` offers it to agents as MCP tools.
Their calls and configuration are in [the Canon](docs/CANON.md#9-read-path).

## Building

Plain Cargo is the primary standalone build and check path. The Rust workspace
is in `crates/` and needs only `rustup`, `cargo`, and `git` on Linux: rustup
reads `rust-toolchain.toml` and installs the toolchain it pins. These are the
exact commands the plain-Cargo CI workflow
([`.github/workflows/cargo.yml`](.github/workflows/cargo.yml)) runs (followed
by smoke-testing the release tarball and `SHA256SUMS` produced by
[`.github/workflows/release.yml`](.github/workflows/release.yml)):

    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets --locked -- -D warnings
    cargo test --workspace --locked
    cargo build --release --locked --bin cn --bin conaryd --bin conary-mcp

SQLite, for the cache of GitHub's answers, is compiled in by the default
`bundled-sqlite` feature (a C compiler is all it needs); build with
`--no-default-features` to link the system's `libsqlite3` instead.

CI runs formatting, clippy, workspace tests, release builds, and release tarball
smoke tests on every PR and push to `main`.

For standalone Linux installation from release tarballs or plain Cargo, the
sample non-NixOS systemd unit
([`packaging/systemd/conaryd.service`](packaging/systemd/conaryd.service)),
the optional NixOS module (`nixosModules.default`), and the audited GitHub App
permissions table, see [docs/standalone.md](docs/standalone.md).

`flake.nix` is an optional standalone Nix packaging, NixOS module, and dev-shell
wrapper with no `FieldmouseWorks/burrow` dependency. It builds the same binaries
wrapped with `git`, exports `nixosModules.default` (`services.conary.*`), and
runs workspace and module checks in a sandbox:

    nix develop        # a shell with the pinned toolchain and git
    nix build          # build cn, conaryd and conary-mcp wrapped with git
    nix flake check    # rustfmt, clippy, workspace tests, package-git, nixos-module and secrets

## License

MIT licensed. See [LICENSE](LICENSE).
