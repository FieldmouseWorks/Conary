# Standalone Linux installation and operator prerequisites

Conary runs on any standard Linux host without Nix or NixOS. It ships three
binaries (`cn`, `conaryd`, and `conary-mcp`), expects `git` on `PATH` for `cn`
and `conary-mcp` (`why` runs `git blame` in the caller's checkout; `conaryd`
runs no git itself), and reads all paths, tokens, and service settings from
flags, environment variables, and JSON configuration files.

## Installing

### Option 1: Release tarball

Tagged releases publish a Linux archive (`conary-<version>-<target>.tar.gz`)
and `SHA256SUMS` built by
[`.github/workflows/release.yml`](../.github/workflows/release.yml). Each
archive contains `bin/cn`, `bin/conaryd`, `bin/conary-mcp`, `LICENSE`, and
`systemd/conaryd.service` (test and example binaries such as
`conary-flow-test-plugin`, `conary-execution-test-plugin`, and
`conary-example-plugin` are excluded).

Download the archive and `SHA256SUMS` for a release tag, verify the checksum,
and install the binaries to `/usr/local/bin`:

```sh
VERSION=v0.1.0
TARGET=x86_64-unknown-linux-gnu
ARCHIVE="conary-${VERSION}-${TARGET}.tar.gz"

sha256sum -c SHA256SUMS
tar -xzf "$ARCHIVE"
sudo install -m 0755 "conary-${VERSION}-${TARGET}/bin/cn" /usr/local/bin/cn
sudo install -m 0755 "conary-${VERSION}-${TARGET}/bin/conaryd" /usr/local/bin/conaryd
sudo install -m 0755 "conary-${VERSION}-${TARGET}/bin/conary-mcp" /usr/local/bin/conary-mcp
```

Verify the installed binaries:

```sh
cn --help
conaryd --help
conary-mcp --help
```

### Option 2: Build from source with plain Cargo

Plain Cargo requires only `rustup`, `cargo`, and `git` on Linux (`rustup`
reads [`rust-toolchain.toml`](../rust-toolchain.toml) automatically). These
commands match [`.github/workflows/cargo.yml`](../.github/workflows/cargo.yml):

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release --locked --bin cn --bin conaryd --bin conary-mcp

sudo install -m 0755 target/release/cn /usr/local/bin/cn
sudo install -m 0755 target/release/conaryd /usr/local/bin/conaryd
sudo install -m 0755 target/release/conary-mcp /usr/local/bin/conary-mcp
```

## Running `conaryd` with systemd

A non-NixOS sample unit lives at
[`packaging/systemd/conaryd.service`](../packaging/systemd/conaryd.service)
(and inside each release tarball at `systemd/conaryd.service`). It uses
standard Linux paths managed by systemd:

- Binaries: `/usr/local/bin/conaryd` (and `/usr/local/bin/cn` when flow
  workers are enabled)
- Ledger state: `/var/lib/conary` (`StateDirectory=conary`, mode `0700`)
- Unix socket: `/run/conary/conaryd.sock` (`RuntimeDirectory=conary`, mode
  `0750`)
- Configuration and secrets: `/etc/conary` (`ConfigurationDirectory=conary`,
  mode `0750`)
- Optional environment file: `/etc/conary/conaryd.env`
- Cache: the unit's cache directory, `%C/conary` (`CacheDirectory=conary`,
  mode `0700`), for the flow's `--cache-dir` ([The cache](#the-cache))

### Initial setup

1. Create the dedicated service user and group:

   ```sh
   sudo useradd --system --user-group --no-create-home --shell /usr/sbin/nologin conary
   ```

   Add any local users who should query `/run/conary/conaryd.sock` (for
   example via `conary-mcp`) to the `conary` group. Anyone who can open the
   socket can read the full ledger ([the Canon](https://github.com/FieldmouseWorks/burrow/blob/main/docs/CANON.md)).

2. Prepare `/var/lib/conary` and initialize the ledger as the `conary` user
   (`conaryd` refuses to start until `cn init` has initialized and anchored
   the ledger):

   ```sh
   sudo install -d -o conary -g conary -m 0700 /var/lib/conary
   sudo -u conary env \
     CONARY_LEDGER=/var/lib/conary \
     CONARY_ANCHOR_REPO=owner/ledger \
     CONARY_TOKEN_COMMAND=/usr/local/bin/conary-token \
     /usr/local/bin/cn init
   ```

   You can pass `GH_TOKEN` instead of `CONARY_TOKEN_COMMAND` if a single token
   covers every repository, though GitHub App installation tokens are scoped
   per owner and typically use `CONARY_TOKEN_COMMAND`
   ([`tokens.rs`](../crates/conary-github/src/tokens.rs)).

3. Install and start the systemd unit:

   ```sh
   sudo install -m 0644 packaging/systemd/conaryd.service /etc/systemd/system/conaryd.service
   sudo systemctl daemon-reload
   sudo systemctl enable --now conaryd.service
   sudo systemctl status conaryd.service
   ```

4. Optional listeners (`--events-config` and `--gate-reuse-config`):

   The sample unit serves the read-only ledger Unix socket at
   `/run/conary/conaryd.sock`. A conaryd given `--events-config` or
   `--gate-reuse-config` runs verified webhook ingress and flow passes (in
   [the Canon](https://github.com/FieldmouseWorks/burrow/blob/main/docs/CANON.md)),
   or [gate-reuse lookups](gate-reuse.md),
   instead of the socket, so each runs in a unit of its own beside it:

   - Place your machine-owned JSON configs and webhook secret in
     `/etc/conary` owned by `conary:conary` with restrictive permissions
     (`0600` for secrets). Keep the flow's `data` under `/var/lib/conary`
     (for example `/var/lib/conary/data`), which `ProtectSystem=strict` keeps
     writable via `StateDirectory=conary`, and back it up
     ([The flow's database](#the-flows-database)).
   - The events configuration is machine-owned JSON, with unknown fields
     rejected; `cn flow settings --schema` prints every option. A minimal
     `/etc/conary/events.json`:

     ```json
     {
       "listen": "127.0.0.1:8090",
       "secret_path": "/etc/conary/webhook-secret",
       "repos": ["example/project"],
       "data": "/var/lib/conary/data",
       "flow_config": "/etc/conary/flow.json",
       "policy": "/etc/conary/policy.json",
       "token_command": "/usr/local/bin/conary-token",
       "anchor_repo": "example/ledger",
       "worker": "/usr/local/bin/cn"
     }
     ```

   - Copy the sample unit (to `conary-flow.service`, say) and give the copy
     `CONARY_EVENTS_CONFIG=/etc/conary/events.json` and/or
     `CONARY_GATE_REUSE_CONFIG=/etc/conary/gate-reuse.json`, or override its
     `ExecStart` as shown in the comments in
     [`packaging/systemd/conaryd.service`](../packaging/systemd/conaryd.service).
     Whatever stops a role's work stops its conaryd, for its unit to start
     again.
   - To pause or resume `conaryd` against its configured `data` directory,
     pass `--events-config /etc/conary/events.json` (or `--data
     /var/lib/conary/data`) as the `conary` user:

     ```sh
     sudo -u conary /usr/local/bin/cn flow pause --all --events-config /etc/conary/events.json --reason "maintenance"
     sudo -u conary /usr/local/bin/cn flow resume --all --events-config /etc/conary/events.json
     ```
   - Give the flow's unit `--cache-dir %C/conary` (or `CONARY_CACHE_DIR`),
     so the cache of GitHub's answers sits apart from the state you back up
     ([The cache](#the-cache)).
   - If you run custom flow plugins or token helpers that require a JIT
     runtime (such as Node.js), relax `MemoryDenyWriteExecute=no` in a
     drop-in override.
   - Terminate TLS in front of the HTTP listener(s).

## Two-tier standalone model

A standalone Linux deployment without Nix or external infrastructure supports
two clear operating tiers:

- **Tier 1 — Core standalone (zero plugins):** `cn`, `conaryd`, and `conary-mcp`
  work out of the box with no plugins configured. You get the signed,
  GitHub-anchored ledger (`cn init`, `sync`, `ingest`, `backfill`, `verify`),
  `cn why` (including from `refs/notes/conary` in a fresh clone), `cn search`,
  `cn class`, `cn policy`, `cn undo`, `cn attest`, gate reuse
  (`conaryd --gate-reuse-config`), and the merge train (`cn train`, plus
  `conaryd --events-config` landing changes whose CI checks are green and need
  no plugin step). In `conaryd --events-config`, any flow step whose executable
  is omitted from `plugins` in `flow.json` simply waits with no plugin
  configured.
- **Tier 2 — Full automated landing flow (with plugins):** Configure
  [`conary-plugin v5`](plugins.md) executables under `plugins` in `flow.json`
  (`fix`, `judge`, `proof`, and optionally `job`). You can supply your own
  executables, use an external plugin suite, or build Conary's distro-agnostic
  reference plugins (`conary-proof-plugin` and `conary-cmd-plugin`) from source
  with plain Cargo:

  ```sh
  cargo build --release --locked --bin conary-proof-plugin --bin conary-cmd-plugin
  cn plugin check target/release/conary-proof-plugin
  cn plugin check target/release/conary-cmd-plugin
  ```

  Point `plugins` in `flow.json` at small executable wrappers (or systemd
  environment settings) that pass `CONARY_PROOF_CONFIG` and
  `CONARY_CMD_PLUGIN_CONFIG` to those binaries:

  ```json
  {
    "plugins": {
      "proof": "/usr/local/lib/conary/proof-wrapper",
      "fix": "/usr/local/lib/conary/cmd-wrapper",
      "judge": "/usr/local/lib/conary/cmd-wrapper"
    }
  }
  ```

  See [`docs/plugins.md#standalone-reference-plugins`](plugins.md#standalone-reference-plugins)
  for configuration schemas, tree-binding guarantees, and evidence attestation
  requirements.

## The cache

`cn` and `conaryd`'s flow keep GitHub's answers, each with its ETag, and the
merge bases GitHub worked out in one SQLite database, `cache.db`, so a read
that finds nothing new costs none of the primary rate limit; a comparison's
diff is kept apart from its JSON, under the URL with `#diff` after it. What
a commit, or a comparison of two, named by full SHAs says is fixed by them,
so each pass (and the gate-reuse lookup, while its configuration stays)
also keeps those answers in memory, up to 16 MiB, and asks GitHub for each
only once.
It's only a cache: losing it costs API calls, never a decision.

- **Where:** `--cache-dir` / `CONARY_CACHE_DIR` on `cn` and `conaryd`, or by
  default `cache` in the reader's own directory: the ledger's for `cn`'s
  writer (`sync`, `ingest`, `class`, ...), the events configuration's `data`
  for the flow (`conaryd`, `cn flow`). Pointing both at one directory shares
  one database; the writer's and the flow's answers stay apart in it, as
  their tokens differ. The directory is made mode `0700` and gets a
  `CACHEDIR.TAG`, so backups that honour the convention skip it.
- **Limits:** an answer no read has used for 14 days goes, and past 512 MiB
  the least recently used go, both at each open and each flow pass. Merge
  bases never change and are kept.
- **Repair:** a database that's missing, isn't one, is damaged, or was made
  by another version's schema (its `user_version`, older or newer) is made
  again, empty, without failing a start or a pass. `cn cache` looks into it
  and repairs it by hand while the daemons run: `stats`, `list`, `get`,
  `delete`, `prune`, `clear` and `audit`. Every change needs `--reason` and
  is recorded, with who made it, in the database's append-only audit table.
  It opens the writer's cache, or the flow's with `--data` or
  `--events-config`, or the one `--cache-dir` names, and refuses one that
  isn't there rather than make it:

  ```sh
  sudo -u conary /usr/local/bin/cn cache --cache-dir <dir> stats
  sudo -u conary /usr/local/bin/cn cache --cache-dir <dir> clear etags --reason "token rotated"
  ```

  A rebuild (a schema change, or a damaged file) empties the audit too.
- **Before it:** the earlier stores are retired at the first open: the
  `merge-bases` file's merge bases move into the database and the file goes,
  and the `etags/` and `flow-etags/` stores of a file per answer are removed
  when they carry their cache tag (every one opened since the tag came in);
  an untagged one is left for you to remove.

## The op log's segments

The ledger's op log is its sealed segments, in order, then the active log,
`ops.jsonl`. A writer rotates the active log once it holds 64 MiB or 100,000
ops, under the ledger's lock: its bytes are compressed, unchanged, into
`segments/ops-<first_seq>-<last_seq>.jsonl.zst`, the whole ledger as it
stood at its last op is written to `checkpoints/ckpt-<last_seq>.json.zst`,
signed by the ledger's key (its `format_version`, `seq`, `head_op_id`,
`prev_checkpoint` and that checkpoint's BLAKE3, the segment's BLAKE3 and
time span, and the state's BLAKE3), and `manifest.json` naming both is
renamed into place. Then the
active log is started again after them. The sealed files are mode `0644` in
`0755` directories, `manifest.json` `0644`, whatever the umask. Rotating
adds no op, so `refs/conary/anchor` doesn't move.

- **By hand:** `cn ledger rotate` seals the active log now, whatever its
  size; `cn ledger segments` lists the segments and their checkpoints.

  ```sh
  sudo -u conary CONARY_LEDGER=/var/lib/conary /usr/local/bin/cn ledger rotate --human
  sudo -u conary CONARY_LEDGER=/var/lib/conary /usr/local/bin/cn ledger segments --human
  ```

- **Crashes:** `manifest.json` renamed into place is the rotation's commit.
  A writer stopped before it leaves sealed files the manifest doesn't name
  beside an active log that still holds their ops; one stopped after leaves
  an active log that still holds what was sealed, which readers leave out
  and the next writer cuts, once it holds exactly the segment's bytes and
  the segment hashes as its checkpoint signed. Nothing is lost or read twice
  either way.
- **Sealed files are never removed.** Only the staged `.…new` files a
  rotation never put in place are swept. A sealed file the manifest doesn't
  name is kept: a rotation that seals the same ops again keeps it when it
  holds the same bytes, and refuses when it holds others. When the active
  log holds no op and a sealed file seals ops past what the manifest names,
  `manifest.json` is missing or older than it, and the ledger is refused,
  for reads and writes alike, until it's restored.
- **Readers** (`cn`, `conaryd`, the ledger index) trust nothing in
  `manifest.json`, which isn't signed, until each checkpoint it names
  names the one before it by its BLAKE3 and the newest verifies against
  `key.pub`, so vouching for them all; an older one's signature is checked
  again when its state is read. They start from the newest checkpoint, its
  state hash checked, and read the active log after it; `cn at` starts
  from the newest checkpoint before its time. A read that a rotation
  overtakes reads again. The ledger directory can be read-only to them.
- **Verifying:** `cn verify` checks the anchor's tip on GitHub against the
  log: every checkpoint's signature, the newest one's state, and every op
  after it, each signature checked. `cn verify --full` checks every move on
  the anchor and every sealed segment too, each op's id, hash link and
  signature, each segment's BLAKE3 and each checkpoint's state hash,
  streaming, in memory that doesn't grow with the log.
- **Backups:** back the whole ledger directory up: `key`, `key.pub`,
  `anchor`, `ops.jsonl`, `manifest.json`, `segments/` and `checkpoints/`.
- **Upgrading:** upgrade every binary that reads the ledger (`cn`,
  `conaryd`, `conary-mcp`) before the first rotation. A build from before
  segments reads only `ops.jsonl`, so it can't read a rotated ledger.
- **Rolling back** to a build from before segments: stop every writer and
  run `cn ledger rotate` once with this build, which finishes a rotation a
  crash left half done and seals the rest. Then, as the ledger's user, put
  the log back together as one file from the segments `manifest.json`
  names, in its order (a crash can leave others beside them). The result
  is byte for byte the log the ledger would have had without them, one line
  per op: as many lines as the last segment's `last_seq` in
  `cn ledger segments`. Keep the sealed files aside until the older build's
  `cn verify` passes; `verified` only lets an open skip signatures it
  checked before:

  ```sh
  cd /var/lib/conary
  { for s in $(jq -r '.segments[].file' manifest.json); do zstd -dc "$s"; done; cat ops.jsonl; } > ops.jsonl.whole
  wc -l < ops.jsonl.whole
  mkdir sealed && mv manifest.json segments checkpoints sealed/
  rm -f verified
  mv ops.jsonl.whole ops.jsonl
  ```

## The ledger index

`conaryd` (both socket and gate-reuse modes) and `cn` keep a private,
rebuildable SQLite WAL index (`ledger-index.db`) over the op log, with FTS5
intent search (`cn search`). The op log remains the sole cryptographic
source of truth: every cold build streams and verifies every sealed segment,
held to the hash its checkpoint signed, then `ops.jsonl`, and every
incremental catch-up verifies the prefix BLAKE3 digest and each newly
appended op's hash chain and signature, reading the ops sealed since from
their segments when a rotation came between.

- **Where:** `--index-dir` / `CONARY_INDEX_DIR` on `cn` and `conaryd`. When
  unset, Conary checks systemd's `CACHE_DIRECTORY` (`$CACHE_DIRECTORY/ledger-index`),
  then `index` under the ledger directory when owned by the current UID, and
  otherwise a per-user directory under `$XDG_CACHE_HOME/conary/index` so
  different UIDs never share a WAL `-shm` file. The dedicated index directory
  is mode `0700` and tagged with `CACHEDIR.TAG` (never the ledger root itself).
- **Repair:** any missing, corrupt, incomplete, wrong-key, or different-schema
  (`user_version`, older or newer) database is removed and rebuilt cleanly
  from the op log. Real op log corruption or anchor mismatches are never
  masked. `cn index status`, `cn index verify`, `cn index rebuild`, and
  `cn index clear` inspect, verify, rebuild, or remove the index by hand.

## The flow's database

`conaryd`'s flow keeps its operational state in one private SQLite WAL
database, `flow.db` (`user_version = 2`):

- the mailbox (repositories whose passes are pending or running, their waits,
  failures and recoveries, GitHub's rate-limit hold and the machine's pause),
- webhook deliveries and owned status markers (kept for 24 hours),
- per-PR flow records (`pr_records`, with only open PRs loaded on each pass),
  and
- worker job records (`jobs`, holding each job's request, answer, cancellation
  reason, slot-wait state, and `log_tail` capped at 64 KiB instead of lingering
  `.job`/`.answer`/`.cancel`/`.wait`/`.log` sidecar files).

It's the flow's working state, not a cache: it has no `CACHEDIR.TAG`, nothing
rebuilds it, and it's backed up with the rest of `data`. A clean `SIGTERM` or
`SIGINT` shutdown checkpoints `flow.db-wal` into `flow.db` via `TRUNCATE` once
no other connection holds the log, while a crash or `SIGKILL` (or an active
reader at shutdown) can still leave committed pages in `flow.db-wal`: include
`flow.db-wal` when copying or backing up `flow.db`, or run
`cn flow db checkpoint --reason "..."` first so `flow.db` alone holds them.

- **Where and what stays on disk:** `flow.db`, with its `-wal` and `-shm`, in
  the events configuration's `data`. `conaryd` makes the directory mode `0700`;
  one already there must belong to `conaryd`'s user and not be writable by
  group or others. The database and its sidecars are mode `0600`. A symlink in
  place of any of them, or one of another user's, is refused. Three things stay
  files beside `flow.db`:
  - `events.lock`, so one `conaryd` works a data directory at a time;
  - pause files (`data/flow/machine.pause` and `data/flow/<owner>/<repo>/pause`),
    so `cn flow pause` stops landing immediately without touching `conaryd` or
    SQLite; and
  - ephemeral kernel-`flock`ed `.running` lock files **only while a worker
    process is alive** (removed immediately on worker exit/reap so zero sidecar
    files linger once a job finishes).
- **Retention and compaction:** automatic upkeep prunes deliveries and owned
  statuses older than 24 hours, closed `pr_records` older than 14 days (when no
  active jobs remain), and finished `jobs` older than 14 days (for non-open
  PRs), followed by `PRAGMA incremental_vacuum` and a daily-on-idle
  `wal_checkpoint(TRUNCATE)`. Open PRs and active or unreaped jobs are never
  pruned.
- **Refused, never rebuilt:** a database from a newer `conaryd` (its
  `user_version`), one that isn't the flow's, or one missing a table fails the
  start, the database left as it was. Restore it from a backup, or move it
  aside with its `-wal` and `-shm` for `conaryd` to start an empty one: its
  repositories' passes run again at their next event.
- **Unified local status:** `cn flow status OWNER/REPO [PR]` (or `--pr N`,
  `--json`, `--human`, `--socket`, optional `--config`) joins `flow.db`
  (`READONLY`) with `ledger-index.db` (`READONLY`, falling back to `conaryd`'s
  Unix socket and degrading cleanly when unavailable) locally with zero GitHub
  API calls; it asks `conaryd` on one connection, each ask within 2 s, and no
  more once one goes unanswered, showing stage, next step, wait/retry countdowns,
  class and raises, train seat/candidate state, active and recent jobs, and any
  degraded paths. Its `ledger_source` says where the ledger's facts came from:
  `"index"`, `"socket"` (`conaryd` answered an ask, `"result": null` for a
  change it doesn't hold included) or `"unavailable"`. Then, and only then,
  `ledger_unavailable` beside it says why, for the index and the socket each,
  and `--human` says the same on its first line, as
  `ledger: unavailable (index absent; socket timed out)`:

  ```json
  "ledger_source": "unavailable",
  "ledger_unavailable": {"index": {"error": "ledger index sqlite: file is not a database"}, "socket": "refused"}
  ```

  - `index`: `"absent"` (no `ledger-index.db` in the index directory),
    `"not_ready"` (one that isn't a regular file, has a schema other than this
    build's, or whose build isn't finished) or `{"error": "..."}` (one that
    fails to open or read).
  - `socket`: `"not_given"` (no `--socket` or `CONARY_SOCKET`), `"not_asked"`
    (one given, but no PR with a record in `flow.db` to ask it about),
    `"unreachable"` (nothing at the path, or nothing listening on it:
    `ECONNREFUSED` from a socket file a daemon left behind is here, not under
    `refused`), `"refused"` (`conaryd` turned the connection away: its backlog
    full, or serving all the connections it takes), `"timed_out"` (an ask had
    no reply within its 2 s) or `{"error": "..."}` (anything else: the error
    `conaryd` answered with, a reply that doesn't read, or the connection
    closed unanswered). It is the last unanswered ask's reason: the one that
    ended the asking, when one did.

  When `ledger_source` is `"index"` or `"socket"` and a subsequent read or ask
  fails (a corrupt, unreadable, or missing referenced row in `ledger-index.db`,
  or a socket ask that times out, is refused or errors after another ask
  succeeded), the affected entry in `details[]` carries `ledger_unread` using
  the same vocabulary (`{"index": {"error": "..."}}` or
  `{"socket": "timed_out"}`), and a failed or partial repository train read
  carries top-level `train_unread`. Clean absence (no change or train in the
  ledger, or `"result": null` from `conaryd`) omits both fields. `--human`
  appends `[ledger unread: ...]` to the PR line and prints `train: unread (...)`
  or `[unread: ...]` on the train line.

  None is fatal: status still answers from `flow.db`.
- **Repair:** `cn flow db` looks into `flow.db` and repairs it by hand, while
  `conaryd` runs: `status`, `mailbox show [--repo OWNER/REPO]`,
  `mailbox clear-recovery OWNER/REPO`, `mailbox clear-limit`,
  `mailbox unstick-running OWNER/REPO` (refused while `conaryd` runs, as it
  does this for every repository as it starts), `deliveries prune`,
  `deliveries clear`, `records` (`list`, `show`, `reopen`, `delete`, `prune`),
  `jobs` (`list`, `show`, `cancel`, `delete`, `prune`), `checkpoint` (moves the
  log into the database and truncates it) and `audit [--limit N]`. Every change
  needs `--reason`, runs in one transaction, and is recorded with who made it
  in the database's append-only audit table. Clearing a recovery or the limit
  wakes a sleeping `conaryd` at once. It opens the database `--data` or
  `--events-config` names and refuses to make one; a refusal exits `65`:

  ```sh
  sudo -u conary /usr/local/bin/cn flow db --events-config /etc/conary/events.json status
  sudo -u conary /usr/local/bin/cn flow db --events-config /etc/conary/events.json mailbox clear-recovery example/project --reason "token fixed"
  sudo -u conary /usr/local/bin/cn flow db --events-config /etc/conary/events.json records list --repo example/project
  sudo -u conary /usr/local/bin/cn flow db --events-config /etc/conary/events.json jobs list --repo example/project
  ```

- **Before it:** a `conaryd` from before kept the mailbox in
  `data/events.json` (a file of its own, not the events configuration),
  deliveries in `data/deliveries.json`, and per-PR records and job sidecars
  under `data/flow/<owner>/<repo>/` (`<pr>.json`, `open`, `.job`, `.answer`,
  `.cancel`, `.wait`, `.log`). On first open, `conaryd` upgrades `v1 -> v2`
  transactionally (leaving v1 tables untouched), imports any legacy files into
  `flow.db` once, and renames each imported file to `<name>.migrated`
  (`.migrated.1` and on, when taken); a corrupt file rolls back all renames,
  fails the start loudly, and stays untouched.
- **Rolling back:** stop `conaryd`, write the legacy mailbox, deliveries, open
  PR records, and active job sidecars back into `data` from `flow.db`, then
  start the earlier `conaryd`:

  ```sh
  sudo -u conary /usr/local/bin/cn flow export-legacy --events-config /etc/conary/events.json
  ```

  It's refused while `conaryd` runs, and over files already there unless
  `--force`. Starting this `conaryd` again imports what the earlier one left
  in them. Until then, `cn flow db` refuses changes to what they hold, which
  the import would replace.

## GitHub App prerequisites

### Required repository permissions

Every GitHub API call Conary makes lives in
[`crates/conary-github/src/api.rs`](../crates/conary-github/src/api.rs) and
[`crates/conary-github/src/api/`](../crates/conary-github/src/api/). Grant
only the permissions needed for the modes you run:

| GitHub App repository permission | Anchor repo (`CONARY_ANCHOR_REPO`) | Ledger + git notes (`cn init`/`sync`/`ingest`/`backfill`/`class`) | Gate reuse (`conaryd --gate-reuse-config`) | `cn undo` | Merge train (`cn train`) | Full `conaryd` landing flow (`--events-config` / `cn flow`) |
| --- | --- | --- | --- | --- | --- | --- |
| **Metadata** | Read | Read | Read | Read | Read | Read |
| **Contents** | Read & write *(Read only for `cn verify`)* | Read & write *(writes `refs/notes/conary`; Read only if not writing notes)* | Read | Read & write | Read & write | Read & write |
| **Pull requests** | — | Read | Read | Read & write | Read & write | Read & write |
| **Issues** | — | Read | — | Read | Read | Read & write |
| **Checks** | — | Read | Read | Read | Read | Read & write |
| **Commit statuses** | — | Read | — | Read | Read & write | Read & write |
| **Actions** | — | — | Read | — | Read & write *(Read only if never rerunning runs)* | Read & write |
| **Workflows** | — | — | — | Read & write *(only if reverting `.github/workflows/*`)* | Read & write *(only if merging PRs that edit `.github/workflows/*`)* | Read & write *(only if landing/updating PRs that edit `.github/workflows/*`)* |

Notes:

- **Metadata: Read** is granted automatically to all GitHub Apps.
- **Anchor repository isolation:** `CONARY_ANCHOR_REPO` only stores
  `refs/conary/anchor` and needs no Pull requests, Issues, Checks, Commit
  statuses, or Actions permissions unless it is also a tracked repository.
- **CI attestation signing:** `cn attest --sign` runs inside CI jobs using
  GitHub Actions OIDC (`id-token: write`), not the GitHub App token. See
  [`docs/ci-attestation.md`](ci-attestation.md).

### Endpoint-to-permission audit

Each permission in the matrix above traces directly to endpoints implemented
in `crates/conary-github/src/api/`:

- **Ledger anchor** ([`api/writes.rs`](../crates/conary-github/src/api/writes.rs),
  `Anchors`):
  - **Contents: Read** — `GET /repos/{repo}/git/ref/{ref}`,
    `GET /repos/{repo}/git/commits/{sha}`
  - **Contents: Read & write** — `POST /repos/{repo}/git/trees`,
    `POST /repos/{repo}/git/commits`, `POST /repos/{repo}/git/refs`,
    `PATCH /repos/{repo}/git/refs/{ref}` (creates and fast-forwards
    `refs/conary/anchor`)
- **Git notes publishing** ([`api/writes.rs`](../crates/conary-github/src/api/writes.rs),
  `Notes`):
  - **Contents: Read** — `GET /repos/{repo}/git/ref/{ref}`,
    `GET /repos/{repo}/git/commits/{sha}`,
    `GET /repos/{repo}/git/trees/{sha}?recursive=1`
  - **Contents: Read & write** — `POST /repos/{repo}/git/trees`,
    `POST /repos/{repo}/git/commits`, `POST /repos/{repo}/git/refs`,
    `PATCH /repos/{repo}/git/refs/{ref}` (creates and updates
    `refs/notes/conary`)
- **Ledger ingest, sync, backfill, and classification**
  ([`api.rs`](../crates/conary-github/src/api.rs),
  [`api/history.rs`](../crates/conary-github/src/api/history.rs), `Source`):
  - **Pull requests: Read** — `GET /repos/{repo}/pulls`,
    `GET /repos/{repo}/pulls/{number}`,
    `GET /repos/{repo}/pulls/{number}/reviews`,
    `GET /repos/{repo}/commits/{sha}/pulls`
  - **Issues: Read** — `GET /repos/{repo}/issues/{number}/comments`,
    `GET /repos/{repo}/issues/{number}/timeline`
  - **Contents: Read** — `GET /repos/{repo}/commits/{sha}`,
    `GET /repos/{repo}/compare/{base}...{head}` (JSON commit/file comparisons
    and `application/vnd.github.diff`)
  - **Checks: Read** — `GET /repos/{repo}/commits/{sha}/check-runs`,
    `GET /repos/{repo}/check-runs/{run}/annotations`
  - **Commit statuses: Read** — `GET /repos/{repo}/commits/{sha}/statuses`
- **CI attestation verification and gate reuse**
  ([`api/actions.rs`](../crates/conary-github/src/api/actions.rs), `Actions`;
  plus `Source` and `Branches::tree` in [`reuse.rs`](../crates/conary-flow/src/reuse.rs)):
  - **Actions: Read** — `GET /repos/{repo}/actions/jobs/{job}`,
    `GET /repos/{repo}/actions/runs/{run}/artifacts`,
    `GET /repos/{repo}/actions/artifacts/{id}/zip`
  - Public OIDC signing keys (`https://token.actions.githubusercontent.com/.well-known/jwks`)
    are fetched unauthenticated.
- **Merge train** ([`api/writes.rs`](../crates/conary-github/src/api/writes.rs),
  `Branches` and `train::Forge`; plus `Source`, `Actions`, `Anchors`, `Notes`):
  - **Metadata: Read** — `GET /repos/{repo}` (default branch and allowed merge
    methods)
  - **Contents: Read & write** — `GET /repos/{repo}/git/ref/heads/{name}`,
    `GET /repos/{repo}/git/matching-refs/heads/{prefix}`,
    `GET /repos/{repo}/git/commits/{sha}`, `POST /repos/{repo}/git/refs`,
    `DELETE /repos/{repo}/git/refs/heads/{name}`, `POST /repos/{repo}/merges`
  - **Commit statuses: Read & write** — `POST /repos/{repo}/statuses/{sha}`
    (`conary/train`)
  - **Pull requests: Read & write** (and **Contents: Read & write**, plus
    **Workflows: Read & write** when landing changes under
    `.github/workflows/`) — `PUT /repos/{repo}/pulls/{pr}/merge`
  - **Actions: Read & write** — `GET /repos/{repo}/actions/runs/{run}`,
    `POST /repos/{repo}/actions/runs/{run}/rerun`
- **Undo** ([`api/writes.rs`](../crates/conary-github/src/api/writes.rs),
  `undo::Reverts` and `Branches`; plus `Source`, `Anchors`, `Notes`):
  - **Contents: Read & write** — `POST /repos/{repo}/git/commits`,
    `POST /repos/{repo}/git/refs`, `DELETE /repos/{repo}/git/refs/heads/{name}`,
    `POST /repos/{repo}/merges` (plus **Workflows: Read & write** if the
    reverted change touched `.github/workflows/`)
  - **Pull requests: Read & write** — `POST /repos/{repo}/pulls`,
    `GET /repos/{repo}/pulls?state=all&head=...`
- **Full `conaryd` landing flow**
  ([`api/flow.rs`](../crates/conary-github/src/api/flow.rs), `flow::Read`;
  [`api/flow_write.rs`](../crates/conary-github/src/api/flow_write.rs),
  `flow::Write`; plus `Source`, `Actions`, `Branches`, `train::Forge`):
  - **Contents: Read** — `GET /repos/{repo}/activity`
  - **Actions: Read & write** —
    `GET /repos/{repo}/actions/workflows/{workflow}/runs`,
    `GET /repos/{repo}/actions/runs/{run}`,
    `POST /repos/{repo}/actions/workflows/{workflow}/dispatches`,
    `POST /repos/{repo}/actions/runs/{run}/cancel`,
    `POST /repos/{repo}/actions/runs/{run}/rerun-failed-jobs`
  - **Checks: Read & write** —
    `POST /repos/{repo}/check-suites/{suite}/rerequest`
  - **Commit statuses: Read & write** — `POST /repos/{repo}/statuses/{head}`
    (`review-settled`, and the train's `conary/train`)
  - **Issues: Read & write** — `POST /repos/{repo}/issues/{pr}/labels`,
    `DELETE /repos/{repo}/issues/{pr}/labels/{label}`,
    `POST /repos/{repo}/issues/{number}/comments`, and for a two-pass
    review's follow-up issue (`settings.review_shape` `two_pass`)
    `POST /repos/{repo}/issues` and
    `GET /repos/{repo}/issues?state=all&sort=created&direction=desc&per_page=100`
  - **Pull requests: Read & write** (and **Contents: Read & write** for branch
    updates) — `PATCH /repos/{repo}/pulls/{pr}`,
    `PUT /repos/{repo}/pulls/{pr}/update-branch`, plus GraphQL
    (`POST /graphql`) reads (`repository`, `pullRequest`, `reviewThreads`,
    `timelineItems`, `checkSuites`) and mutations
    (`addPullRequestReviewThreadReply`, `resolveReviewThread`,
    `disablePullRequestAutoMerge`)

### Webhook events

For the exact list of webhook events to subscribe to when running
`conaryd --events-config` (exported programmatically by
`conary_flow::events::hook_events()`), authentication requirements, and
receiver configuration, see [the Canon](https://github.com/FieldmouseWorks/burrow/blob/main/docs/CANON.md).
