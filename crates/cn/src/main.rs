//! `cn`, Conary's command line: a thin layer over `conary-core` and
//! `conary-github`. JSON on stdout by default, for agents; `--human` for
//! people.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use serde_json::{Value, json};

use conary_core::index;
use conary_core::ledger::Change;
use conary_core::log;
use conary_core::notes::Links;
use conary_core::op::{Authority, Repo};
use conary_core::why::{self, Why};
use conary_core::{ChangeId, Ledger, LedgerIndex, Policy};
use conary_core::{reader, rpc};
use conary_github::account::Accounts;
use conary_github::anchor::{self, Anchored};
use conary_github::cache::{self, Cache, Scope};
use conary_github::class;
use conary_github::undo::{self, Undid, UndoError};
use conary_github::{Api, Config, Ingested, Tokens, ingest, notes};

mod attest;
mod cache_cmd;
mod exit;
mod gate_cmd;
mod index_cmd;
mod ledger_access;
mod ledger_cmd;
mod search_cmd;
mod sync;
mod trust;
mod undo_cmd;

use undo_cmd::{noted, print_gone, print_undone, print_unrecorded};

#[derive(Parser)]
#[command(
    name = "cn",
    version,
    about = "Conary: the ledger of every change and why it was made",
    after_help = "Exits 75 when GitHub couldn't be asked just now (its rate limit, its own errors, the network): run it again later. Exits 65 when the ledger refused what was asked, so nothing was done: asked again, it refuses again until the ledger changes. `cn attest job` exits 65 when the token doesn't hold."
)]
struct Cli {
    /// Ledger directory (default: $XDG_STATE_HOME/conary).
    #[arg(long, global = true, env = "CONARY_LEDGER")]
    ledger: Option<PathBuf>,
    /// Print for people instead of JSON.
    #[arg(long, global = true)]
    human: bool,
    /// Where `cache.db`, GitHub's answers and merge bases, is kept, for a
    /// place no backup reads (default: `cache` in the ledger's directory).
    #[arg(long, global = true, env = "CONARY_CACHE_DIR")]
    cache_dir: Option<PathBuf>,
    /// Dedicated directory for `ledger-index.db`, the rebuildable SQLite WAL
    /// index over the op log.
    #[arg(long, global = true, env = "CONARY_INDEX_DIR")]
    index_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

impl Cli {
    pub(crate) fn ledger(&self) -> PathBuf {
        self.ledger.clone().unwrap_or_else(log::default_dir)
    }

    pub(crate) fn index_dir(&self) -> PathBuf {
        index::resolve_dir(self.index_dir.as_deref(), &self.ledger())
    }
}

#[derive(clap::Args, Clone)]
struct ApiRemote {
    /// The GitHub API's root.
    #[arg(long, env = "GITHUB_API_URL", default_value = "https://api.github.com")]
    api: String,
    /// A command that prints a token for the repository it's given (as
    /// OWNER/NAME, its last argument), for when each repository's can
    /// differ: a GitHub App's are one owner's each. It's split on whitespace
    /// and run without a shell. A token it prints must stay good for five
    /// minutes, and it exits 75 when GitHub can't be asked just now. Without
    /// it, GH_TOKEN (or GITHUB_TOKEN) is every repository's.
    // Help never shows its value: a credential can be one of its arguments.
    #[arg(long, env = "CONARY_TOKEN_COMMAND", hide_env_values = true)]
    token_command: Option<String>,
}

#[derive(clap::Args)]
struct Remote {
    #[command(flatten)]
    api: ApiRemote,
    /// The repository, as owner/name, whose ref anchors the ledger: `init`
    /// makes it, and every write checks the log against it first and moves
    /// it on after.
    #[arg(long, env = "CONARY_ANCHOR_REPO")]
    anchor_repo: String,
}

#[derive(clap::Args, Clone)]
struct GithubOpts {
    /// Accounts whose review markers are reviews and whose statuses are
    /// landing decisions when `own-context` is set, as LOGIN:ID (a
    /// comma-separated list), matched by numeric id: e.g. SLUG[bot]:ACCOUNT_ID.
    #[arg(long = "reviewer", env = "CONARY_REVIEWERS")]
    reviewers: Vec<Accounts>,
    /// Accounts whose posts are the reviewer's word, recorded unattested, as
    /// LOGIN:ID (a list comma-separated), matched by the numeric id.
    #[arg(long = "review-author", env = "CONARY_REVIEW_AUTHORS")]
    review_authors: Vec<Accounts>,
    /// Reviewer protocol spoken by `review-author` accounts (`conary`, `codex`,
    /// or a JSON adapter object). Defaults to `conary`.
    #[arg(long = "review-adapter", env = "CONARY_REVIEW_ADAPTER")]
    review_adapter: Option<String>,
    /// Status contexts that are a steward's own landing gate, not checks.
    /// When empty (the default), direct GitHub merges onto trunk land without
    /// a steward status; when non-empty (excluding `conary/train`), `reviewer`
    /// must also be set and unsettled merges stay outside.
    #[arg(
        long = "own-context",
        env = "CONARY_OWN_CONTEXTS",
        value_delimiter = ','
    )]
    own_contexts: Vec<String>,
    /// Repositories whose notes may link the sessions and threads their
    /// changes came from. Every other repository's notes leave them out,
    /// since some repos' rules keep them out of their history.
    #[arg(
        long = "session-links",
        env = "CONARY_SESSION_LINKS",
        value_delimiter = ','
    )]
    session_links: Vec<Repo>,
}

#[derive(clap::Args)]
struct GithubArgs {
    #[command(flatten)]
    remote: Remote,
    #[command(flatten)]
    opts: GithubOpts,
    #[command(flatten)]
    trust: trust::TrustArgs,
}

#[derive(Subcommand)]
enum Command {
    /// Set the ledger up: its key, and its anchor on GitHub. Run again, it
    /// finishes a set-up that stopped partway; a ledger whose key was lost
    /// is refused until the key is back.
    Init {
        #[command(flatten)]
        remote: Remote,
    },
    /// Record a pull request's current state in the ledger. Every command
    /// that records also brings the repository's notes up to date.
    Ingest {
        /// The repository, as owner/name.
        repo: Repo,
        /// The PR's number.
        pr: u64,
        /// Reconcile `Outside` + `Closed` direct GitHub merges whose earliest
        /// `Outside` op is at or after this Unix-epoch millisecond timestamp
        /// by appending `Reopen` + `Land` (stewardless mode only).
        #[arg(long)]
        reconcile_outside_since: Option<i64>,
        #[command(flatten)]
        github: GithubArgs,
    },
    /// Bring repositories' open and recently closed pull requests up to
    /// date: what to run on each one's PR events, or on every one in turn.
    ///
    /// The ledger's log is read once for them all, and its lock is let go
    /// between them. Each repository ends as one JSON line on stdout, in
    /// the order they end, with its `repo` and its `outcome`: `done`
    /// (recorded, anchored and its notes written; `prs` lists each PR it
    /// recorded with its `change`, `pr`, `url` and the ops it `recorded`,
    /// and `refused` each undo PR refused alone, by `pr` and `why`),
    /// `unavailable` (GitHub couldn't be asked just now: run it again
    /// later), or `failed` (anything else), the last two with an `error`.
    /// What a repository recorded before it failed is anchored. When the
    /// ledger or its anchor fails, so writing on isn't safe, the sync stops,
    /// and each repository it didn't reach gets a line with `stopped: true`,
    /// `unavailable` if GitHub being unavailable stopped it, else `failed`.
    ///
    /// Exits 0 when every repository is done, 75 when every one that isn't
    /// is unavailable, and 1 otherwise. One that stops before it tries any
    /// repository, on its arguments or its token, prints no lines.
    Sync {
        /// Repositories to sync, as owner/name.
        #[arg(required_unless_present = "owners")]
        repos: Vec<Repo>,
        /// GitHub users or organizations whose non-archived, non-fork
        /// repositories should be discovered and synced in this pass.
        #[arg(long = "owner", env = "CONARY_OWNERS", value_delimiter = ',')]
        owners: Vec<String>,
        /// Initialize and anchor the ledger if `anchor` does not exist yet
        /// before syncing.
        #[arg(long)]
        init_if_missing: bool,
        /// Reconcile `Outside` + `Closed` direct GitHub merges whose earliest
        /// `Outside` op is at or after this Unix-epoch millisecond timestamp
        /// by appending `Reopen` + `Land` (stewardless mode only).
        #[arg(long)]
        reconcile_outside_since: Option<i64>,
        #[command(flatten)]
        github: GithubArgs,
    },
    /// Record every pull request in a repository.
    Backfill {
        /// The repository, as owner/name.
        repo: Repo,
        /// Reconcile `Outside` + `Closed` direct GitHub merges whose earliest
        /// `Outside` op is at or after this Unix-epoch millisecond timestamp
        /// by appending `Reopen` + `Land` (stewardless mode only).
        #[arg(long)]
        reconcile_outside_since: Option<i64>,
        #[command(flatten)]
        github: GithubArgs,
    },
    #[command(flatten)]
    Query(Query),
    /// Answer a query as the ledger stood at a time: from the ops its log
    /// held then, replayed from the newest checkpoint before it.
    At {
        /// In milliseconds since the Unix epoch.
        time: i64,
        #[command(subcommand)]
        query: Query,
    },
    /// Check the log against its anchor on GitHub: the ref's tip, every
    /// checkpoint's signature, the newest one's state, and every op after
    /// it. `--full` checks every move on the ref and every sealed segment
    /// too, op by op.
    Verify {
        #[command(flatten)]
        remote: Remote,
        /// Read every sealed segment and every move on the ref.
        #[arg(long)]
        full: bool,
    },
    /// The op log's sealed segments, and rotating it by hand.
    Ledger {
        #[command(subcommand)]
        command: ledger_cmd::LedgerCommand,
    },
    /// Open the PR that reverts a landed change's landing, as trunk is now,
    /// and record it as the change's undo; or, by session or time, one PR
    /// per repo reverting each change newest first. A revert that conflicts
    /// with what came after opens all the same, for its conflict to be
    /// resolved; one that conflicts with the others' is left out, for an
    /// undo of its own. Run again, it finds those PRs rather than open more.
    #[command(group(clap::ArgGroup::new("what").required(true).args(["change", "actor", "since", "since_green"])))]
    Undo {
        /// Why this undo is needed. Recorded permanently: no secrets or
        /// prompt text. For a red run, include its URL, checks and first error.
        #[arg(long, value_parser = conary_core::op::undo_reason)]
        reason: String,
        /// The change: its id, or its PR as OWNER/NAME#N.
        change: Option<String>,
        /// Every change this agent session landed, in every repo.
        #[arg(long)]
        actor: Option<String>,
        /// Everything that landed on `--repo`'s trunk after this time, in
        /// milliseconds since the Unix epoch.
        #[arg(long, requires = "repo")]
        since: Option<i64>,
        /// The repo `--since` or `--since-green` reverts, as OWNER/NAME.
        #[arg(long, conflicts_with_all = ["change", "actor"])]
        repo: Option<Repo>,
        #[command(flatten)]
        since_green: undo_cmd::SinceGreenArgs,
        #[command(flatten)]
        api: ApiRemote,
        /// The repository, as owner/name, whose ref anchors the ledger
        /// (required for ledger-backed undo; omitted for `--since-green`).
        #[arg(
            long,
            env = "CONARY_ANCHOR_REPO",
            required_unless_present = "since_green"
        )]
        anchor_repo: Option<String>,
        #[command(flatten)]
        github_opts: GithubOpts,
        #[command(flatten)]
        trust: trust::TrustArgs,
    },
    /// A PR's class at a head, and the evidence it needs: what the class
    /// policy says of the files that revision changes, raised by the PR's
    /// labels (`r2` makes it R2, `review` asks for a review round), recorded
    /// once per revision, policy and labels. Refused when the PR's head on
    /// GitHub is another.
    Class {
        /// The repository, as owner/name.
        repo: Repo,
        /// The PR's number.
        pr: u64,
        /// The head to class.
        #[arg(long)]
        head: String,
        /// The class policy, a JSON file (`docs/CANON.md`).
        #[arg(long, env = "CONARY_POLICY")]
        policy: PathBuf,
        #[command(flatten)]
        github: GithubArgs,
    },
    /// Statelessly evaluate a PR merge gate: risk class, immutable timeline
    /// label raises, attested exact-tree CI and negative-run evidence, and
    /// non-author human approvals for `R2` / `review` changes. Needs no local
    /// ledger or anchor repo. Exits 0 on allow, 65 on blocked / needs-human,
    /// and 75 when GitHub is unavailable.
    Gate(gate_cmd::GateArgs),
    /// Check a class policy file (`docs/CANON.md`): read as `cn
    /// class` reads it, a key this cn doesn't know, a bad pattern or a repo
    /// named twice refused. Says the digest a `classify` op names it by. A
    /// machine checks its file when it builds it, so a cn too old for it
    /// fails the build rather than every class it's asked.
    Policy {
        /// The class policy, a JSON file.
        #[arg(env = "CONARY_POLICY")]
        policy: PathBuf,
    },
    /// Attest a gate's or a negative run's result, as a CI job signs it
    /// (docs/ci-attestation.md).
    Attest {
        #[command(subcommand)]
        command: attest::AttestCommand,
    },
    /// The cache of GitHub's answers and merge bases: look into it, prune
    /// or repair it by hand, each change audited with its reason.
    Cache(cache_cmd::CacheArgs),
    /// Full-text search over change intents (summary, body, task).
    Search(search_cmd::SearchArgs),
    /// Inspect, verify, rebuild, or clear `ledger-index.db`.
    Index(index_cmd::IndexArgs),
}

/// What `cn` reads without writing, which `at` asks too.
#[derive(Subcommand)]
enum Query {
    /// List the changes in the ledger.
    Log {
        /// Only this repository's.
        #[arg(long)]
        repo: Option<Repo>,
    },
    /// Why a line is the way it is: the change that landed it. From the
    /// ledger when it's set up here, otherwise from the notes on the
    /// checkout's origin, which it fetches.
    Why {
        /// FILE:LINE, in the checkout at -C.
        at: String,
        /// The checkout.
        #[arg(short = 'C', default_value = ".")]
        dir: PathBuf,
    },
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> ExitCode {
    if let Some(code) = attest::ci::maybe_run_wrapper() {
        return code;
    }
    let cli = Cli::parse();
    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("cn: {e}");
            exit::status(&*e)
        }
    }
}

/// A change named by something the ledger has no change for.
#[derive(Debug)]
struct Unnamed(String);

impl std::fmt::Display for Unnamed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unnamed {}

fn run(cli: &Cli) -> Result<()> {
    match &cli.command {
        Command::Gate(args) => gate_cmd::run(cli, args)?,
        Command::Policy { policy } => {
            let digest = Policy::load(policy)?.digest().to_owned();
            if cli.human {
                println!("{}: a class policy, {digest}", policy.display());
            } else {
                println!("{}", serde_json::json!({ "digest": digest }));
            }
        }
        Command::Ingest {
            repo,
            pr,
            reconcile_outside_since,
            github,
        } => {
            let (mut a, api, config) = write(cli, github, *reconcile_outside_since)?;
            let got = ingest::pull(&mut a.store, &api, &api, &config, repo, *pr);
            // What was recorded before a failure is anchored all the same.
            a.publish(&api)?;
            write_notes(&api, &a, github, repo)?;
            print_ingested(cli, repo, *pr, got?, a.store.ledger());
        }
        Command::Sync {
            repos,
            owners,
            init_if_missing,
            reconcile_outside_since,
            github,
        } => sync::run(
            cli,
            repos,
            owners,
            *init_if_missing,
            github,
            *reconcile_outside_since,
        )?,
        Command::Backfill {
            repo,
            reconcile_outside_since,
            github,
        } => {
            let (api, config) = writer(cli, github, *reconcile_outside_since)?;
            let mut a = open(cli, github, &api)?;
            let got = ingest::backfill(&mut a.store, &api, &api, &config, repo);
            a.publish(&api)?;
            write_notes(&api, &a, github, repo)?;
            let (got, store) = (got?, &a.store);
            // A refused undo PR is that PR's alone: the rest were synced.
            for refused in &got.refused {
                eprintln!("{repo}: {refused}");
            }
            let got = got.ingested;
            if cli.human {
                let recorded: usize = got.iter().map(|g| g.recorded).sum();
                println!("{repo}: {} PRs, {recorded} new ops", got.len());
            } else {
                let all: Vec<Value> = got.iter().map(|g| ingested(g, store.ledger())).collect();
                println!("{}", Value::Array(all));
            }
        }
        Command::Class {
            repo,
            pr,
            head,
            policy,
            github,
        } => {
            let policy = Policy::load(policy)?;
            let (api, config) = writer(cli, github, None)?;
            // The ledger as it is before GitHub is read, then GitHub,
            // before the lock: a class the ledger holds needs no lock, and
            // other writers wait only for the recording.
            let ledger_dir = cli.ledger();
            let mut ledger = reader::Reader::open(&ledger_dir, public_key(cli)?)?;
            let asked = class::ask(
                &mut ledger,
                &api,
                &api,
                &config,
                &policy,
                repo,
                *pr,
                head,
                api.cache(),
            )?;
            drop(ledger);
            let got = match asked {
                class::Asked::Held(got) => got,
                class::Asked::Read(read) => {
                    let mut a = open_unlocked(cli, github, &api)?;
                    let got = class::class(&mut a.store, &api, &api, &policy, *read);
                    a.publish(&api)?;
                    write_notes(&api, &a, github, repo)?;
                    got?
                }
            };
            let said = &got.said;
            if cli.human {
                let because = said
                    .because
                    .as_deref()
                    .map_or(String::new(), |b| format!(" ({b})"));
                let docs = if said.docs {
                    ", documentation only"
                } else {
                    ""
                };
                let raised = if said.raised.is_empty() {
                    String::new()
                } else {
                    format!(", labelled {}", said.raised.join(" and "))
                };
                let review = if said.review() {
                    "a review round"
                } else {
                    "no review round"
                };
                println!(
                    "{repo}#{pr} at {head}: {}{because}{docs}{raised}; needs {review}",
                    said.class
                );
            } else {
                println!(
                    "{}",
                    json!({"pr": pr, "change": got.change.to_string(),
                           "revision": got.revision.to_string(), "class": said.class,
                           "because": said.because, "docs": said.docs,
                           "raised": said.raised, "review": said.review(),
                           "recorded": got.recorded})
                );
            }
        }
        Command::Init { remote } => {
            let api = Api::new(&remote.api.api, tokens(remote)?);
            let ledger = cli.ledger();
            let made = anchor::init(&ledger, &log::key_path(&ledger), &api, &remote.anchor_repo)?;
            let seq = made.anchor.map_or(0, |a| a.seq);
            if cli.human {
                println!(
                    "{}: the ledger, anchored on {} at op {seq}",
                    ledger.display(),
                    remote.anchor_repo
                );
            } else {
                println!(
                    "{}",
                    json!({"anchored": made.anchor.map(|a| a.to_string()), "ops": seq})
                );
            }
        }
        Command::Verify { remote, full } => {
            let ledger = cli.ledger();
            let key = log::load_public_key(&log::public_path(&log::key_path(&ledger)))?;
            let api = Api::new(&remote.api.api, tokens(remote)?);
            let (anchor, read) =
                anchor::verify_log(&ledger, &key, &api, &remote.anchor_repo, *full)?;
            let seq = anchor.map_or(0, |a| a.seq);
            if cli.human {
                println!(
                    "the log holds op {seq}, the anchor on {}; {} ops read, {} segments{}",
                    remote.anchor_repo,
                    read.ops_read,
                    read.segments,
                    if *full { ", all read" } else { "" }
                );
            } else {
                println!(
                    "{}",
                    json!({"anchored": anchor.map(|a| a.to_string()), "ops": seq,
                           "full": full, "segments": read.segments, "read": read.ops_read})
                );
            }
        }
        Command::Ledger { command } => ledger_cmd::run(cli, command)?,
        Command::Query(q) => query(cli, q, None)?,
        Command::At { time, query: q } => query(cli, q, Some(*time))?,
        Command::Undo {
            reason,
            change,
            actor,
            since,
            repo,
            since_green,
            api,
            anchor_repo,
            github_opts,
            trust,
        } => {
            if since_green.since_green {
                let repo = repo
                    .as_ref()
                    .ok_or("--repo OWNER/NAME is required with --since-green")?;
                return undo_cmd::run_since_green(
                    cli,
                    &api.api,
                    api.token_command.as_deref(),
                    repo,
                    reason.clone(),
                    since_green,
                );
            }
            let github = GithubArgs {
                remote: Remote {
                    api: api.clone(),
                    anchor_repo: anchor_repo
                        .clone()
                        .ok_or("--anchor-repo is required for ledger-backed undo")?,
                },
                opts: github_opts.clone(),
                trust: trust.clone(),
            };
            let github = &github;
            let (mut a, api, config) = write(cli, github, None)?;
            let got = match (change, actor, since.zip(repo.as_ref())) {
                (Some(change), ..) => {
                    let id = named(a.store.ledger(), change)?;
                    undo::undo(&mut a.store, &api, &api, &config, id, reason).map(|u| Undid {
                        undos: vec![u],
                        gone: Vec::new(),
                    })
                }
                (_, Some(session), _) => {
                    undo::undo_actor(&mut a.store, &api, &api, &config, session, reason)
                }
                (_, _, Some((since, repo))) => {
                    undo::undo_since(&mut a.store, &api, &api, &config, repo, since, reason)
                }
                _ => unreachable!("clap asks for one of them"),
            };
            let got = match got {
                Err(stopped)
                    if matches!(&*stopped.error, UndoError::Refused(_))
                        && stopped.done.undos.is_empty()
                        && stopped.done.gone.is_empty()
                        && stopped.unrecorded.is_none() =>
                {
                    return Err(stopped.into());
                }
                other => other,
            };
            // What it opened is told first, the undos a run that stopped
            // had by then included: they're PRs on GitHub, whatever stops
            // it after them.
            let (done, unrecorded) = match &got {
                Ok(done) => (done, None),
                Err(stopped) => (&*stopped.done, stopped.unrecorded.as_ref()),
            };
            for u in &done.undos {
                print_undone(cli, u, a.store.ledger());
            }
            if let Some(u) = unrecorded {
                print_unrecorded(cli, u);
            }
            print_gone(cli, &done.gone);
            a.publish(&api)?;
            // Whatever was recorded before a failure is published, and so
            // are its repos' notes.
            let named_id = change
                .as_ref()
                .and_then(|c| named(a.store.ledger(), c).ok());
            let repos = noted(a.store.ledger(), done, named_id, repo.as_ref());
            let notes = repos
                .iter()
                .try_for_each(|r| write_notes(&api, &a, github, r));
            // The run's own failure is what it exits with: notes it
            // couldn't write after it are the next run's to write.
            got?;
            notes?;
        }
        Command::Attest { command } => attest::run(cli, command)?,
        Command::Cache(args) => cache_cmd::run(cli, args)?,
        Command::Search(args) => search_cmd::run(cli, args)?,
        Command::Index(args) => index_cmd::run(cli, args)?,
    }
    Ok(())
}

/// A query's answer, from the ledger as it is or as it stood `at` a time.
fn query(cli: &Cli, q: &Query, at: Option<i64>) -> Result<()> {
    match q {
        Query::Log { repo } => {
            if at.is_none()
                && let Some(idx) = open_index(cli)?
            {
                if cli.human {
                    for c in idx.changes_in(repo.as_ref())? {
                        println!("{}", line(&c));
                    }
                } else {
                    println!(
                        "{}",
                        Value::Array(idx.list(repo.as_ref(), None, None, None)?)
                    );
                }
                return Ok(());
            }
            let ledger = read(cli, at)?;
            let changes = ledger
                .changes()
                .filter(|c| repo.as_ref().is_none_or(|r| &c.repo == r));
            if cli.human {
                for c in changes {
                    println!("{}", line(c));
                }
            } else {
                println!("{}", Value::Array(changes.map(rpc::summary).collect()));
            }
        }
        Query::Why { at: line, dir } => {
            let (file, n) = line
                .rsplit_once(':')
                .and_then(|(f, n)| Some((f, n.parse::<u32>().ok()?)))
                .ok_or("give the line as FILE:LINE")?;
            let file = Path::new(file);
            let why = if log::public_path(&log::key_path(&cli.ledger())).exists() {
                if at.is_none()
                    && let Some(idx) = open_index(cli)?
                {
                    let blamed = why::blame(dir, file, n)?;
                    let notes = idx.landings(&blamed.repo, Some(&blamed.onto), Links::Kept)?;
                    blamed.why(why::Source::Ledger, notes)
                } else {
                    why::why(&read(cli, at)?, dir, file, n)?
                }
            } else if at.is_none() {
                why::why_from_notes(dir, file, n)?
            } else {
                return Err(
                    "at a time, why needs the ledger here: the notes hold what's landed now".into(),
                );
            };
            print_why(cli, &why);
        }
    }
    Ok(())
}

/// Opens the SQLite `LedgerIndex` when writable; returns `Ok(None)` only when
/// `--index-dir` is unset and the default index storage is unavailable or
/// unwritable. Never masks ledger verification or replay errors.
pub(crate) fn open_index(cli: &Cli) -> Result<Option<LedgerIndex>> {
    let key = public_key(cli)?;
    let ledger = cli.ledger();
    let index_dir = cli.index_dir();
    match LedgerIndex::open(&ledger, &index_dir, key) {
        Ok(idx) => Ok(Some(idx)),
        Err(e) if cli.index_dir.is_none() && e.is_storage_unavailable() => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn tokens(remote: &Remote) -> Result<Tokens> {
    choose_tokens(
        remote.api.token_command.as_deref(),
        std::env::var("GH_TOKEN").ok().as_deref(),
        std::env::var("GITHUB_TOKEN").ok().as_deref(),
    )
}

/// The token command's, or else GH_TOKEN's, or else GITHUB_TOKEN's. An empty
/// one is none, as gh reads them.
fn choose_tokens(
    command: Option<&str>,
    gh_token: Option<&str>,
    github_token: Option<&str>,
) -> Result<Tokens> {
    fn set(v: Option<&str>) -> Option<&str> {
        v.filter(|v| !v.trim().is_empty())
    }
    if let Some(command) = set(command) {
        return Ok(Tokens::command(command)?);
    }
    let token = set(gh_token)
        .or(set(github_token))
        .ok_or("set GH_TOKEN (or GITHUB_TOKEN, or a token command) to reach GitHub")?;
    Ok(Tokens::given(token))
}

/// The ledger, open for writing once its log holds the anchor on GitHub,
/// holding its writer lock until dropped.
fn write(
    cli: &Cli,
    github: &GithubArgs,
    reconcile_outside_since: Option<i64>,
) -> Result<(Anchored, Api, Config)> {
    let (api, config) = writer(cli, github, reconcile_outside_since)?;
    let anchored = open(cli, github, &api)?;
    Ok((anchored, api, config))
}

/// The ledger, open for writing without holding its writer lock: for `cn
/// class`, whose operations take the ledger lock only when recording.
fn open_unlocked(cli: &Cli, github: &GithubArgs, api: &Api) -> Result<Anchored> {
    let ledger = cli.ledger();
    let key = log::load_signing_key(&log::key_path(&ledger))?;
    Ok(anchor::open(&ledger, key, api, &github.remote.anchor_repo)?)
}

/// GitHub as the ledger's writer reads it, and what ingest trusts: neither
/// takes the ledger's lock.
fn writer(
    cli: &Cli,
    github: &GithubArgs,
    reconcile_outside_since: Option<i64>,
) -> Result<(Api, Config)> {
    // A cache that can't be opened isn't used: every read is asked in full,
    // and the command goes on.
    let cache = cache::kept(
        Cache::open_for(cli.cache_dir.as_deref(), &cli.ledger()),
        "cn",
    );
    let api = Api::new(&github.remote.api.api, tokens(&github.remote)?)
        .with_store(cache.map(|c| c.etags(Scope::Ledger)));
    let review_adapter = match github.opts.review_adapter.as_deref() {
        Some(spec) => conary_github::reviews::ReviewAdapter::parse(spec)?,
        None => conary_github::reviews::ReviewAdapter::default(),
    };
    let config = Config {
        reviewers: github.opts.reviewers.iter().collect(),
        review_authors: github.opts.review_authors.iter().collect(),
        review_adapter,
        own_contexts: github
            .opts
            .own_contexts
            .iter()
            .map(|c| c.trim())
            .filter(|c| !c.is_empty())
            .map(str::to_owned)
            .collect(),
        reconcile_outside_since,
        trust: trust::build_trust(&github.trust)?,
    };
    config.check()?;
    Ok((api, config))
}

/// The ledger, open for writing: this takes its lock, held until it's
/// dropped. A command's reads under it must still hold when it writes.
fn open(cli: &Cli, github: &GithubArgs, api: &Api) -> Result<Anchored> {
    let ledger = cli.ledger();
    let key = log::load_signing_key(&log::key_path(&ledger))?;
    let mut anchored = anchor::open(&ledger, key, api, &github.remote.anchor_repo)?;
    anchored.store.hold()?;
    Ok(anchored)
}

/// Brings `repo`'s notes up to date with what the ledger now holds.
fn write_notes(api: &Api, a: &Anchored, github: &GithubArgs, repo: &Repo) -> Result<()> {
    notes::publish(api, a.store.ledger(), repo, links(github, repo))?;
    Ok(())
}

/// Whether `repo`'s notes may link sessions.
fn links(github: &GithubArgs, repo: &Repo) -> Links {
    if github.opts.session_links.contains(repo) {
        Links::Kept
    } else {
        Links::Left
    }
}

/// The ledger, verified against its public key and the anchor its writer
/// kept beside it: as it is, or as it stood `at` a time. Reading takes no
/// lock and never leaves the box.
fn read(cli: &Cli, at: Option<i64>) -> Result<Ledger> {
    let key = public_key(cli)?;
    let ledger = cli.ledger();
    Ok(match at {
        None => reader::read(&ledger, &key)?,
        Some(t) => reader::read_at(&ledger, &key, t)?,
    })
}

/// The key the ledger's log is checked with.
fn public_key(cli: &Cli) -> Result<ed25519_dalek::VerifyingKey> {
    let ledger = cli.ledger();
    Ok(
        log::load_public_key(&log::public_path(&log::key_path(&ledger)))
            .map_err(|e| format!("{e} (has `cn init` set up {}?)", ledger.display()))?,
    )
}

/// A unit enum as the ledger spells it: `landed`, `ci`, `pass`.
fn word(v: impl serde::Serialize) -> String {
    match serde_json::to_value(v) {
        Ok(Value::String(s)) => s,
        other => format!("{other:?}"),
    }
}

fn line(c: &Change) -> String {
    let status = word(c.status());
    let summary = c.intent.as_ref().map_or("", |i| i.summary.as_str());
    let mut line = format!(
        "{}#{} {status:<8} {} {summary}",
        c.repo, c.pr, c.author.login
    );
    if let Some(undo) = &c.undo {
        let ids: Vec<String> = undo.reverts.iter().map(|id| id.to_string()).collect();
        line += &format!(" (reverts {})", ids.join(", "));
    }
    if let Some(by) = c.reverted_by {
        line += &format!(" (reverted by {by})");
    }
    line
}

fn ingested(got: &Ingested, ledger: &Ledger) -> Value {
    let c = ledger.change(got.change).expect("ingest recorded it");
    json!({"change": c.id.to_string(), "pr": c.pr, "url": c.url(), "recorded": got.recorded})
}

fn print_ingested(cli: &Cli, repo: &Repo, pr: u64, got: Ingested, ledger: &Ledger) {
    if cli.human {
        println!(
            "{repo}#{pr}: change {}, {} new ops",
            got.change, got.recorded
        );
    } else {
        println!("{}", ingested(&got, ledger));
    }
}

/// A change named by its id, or by its PR as OWNER/NAME#N.
fn named(ledger: &Ledger, said: &str) -> std::result::Result<ChangeId, Unnamed> {
    let Some((repo, pr)) = said.split_once('#') else {
        return said
            .parse()
            .map_err(|e| Unnamed(format!("{said:?} as a change id: {e}")));
    };
    let repo: Repo = repo
        .parse()
        .map_err(|e| Unnamed(format!("{repo:?} as OWNER/NAME: {e}")))?;
    let pr: u64 = pr
        .parse()
        .map_err(|e| Unnamed(format!("{pr:?} as a PR: {e}")))?;
    Ok(ledger
        .by_pr(&repo, pr)
        .ok_or_else(|| Unnamed(format!("{repo}#{pr} isn't in the ledger")))?
        .id)
}

fn print_why(cli: &Cli, why: &Why) {
    if !cli.human {
        println!("{}", serde_json::to_value(why).expect("a why serializes"));
        return;
    }
    let Some(n) = &why.landed else {
        println!(
            "{}: no landing in the {} brought it onto trunk (not landed, not recorded, or trunk moved outside Conary)",
            why.commit,
            word(why.source)
        );
        return;
    };
    println!("{}: {}", n.landing.after, n.url);
    if let Some(summary) = &n.summary {
        println!("  {summary}");
    }
    if let Some(task) = &n.task {
        println!("  task: {task}");
    }
    let session = n.author.session.as_deref().unwrap_or("no session");
    println!("  by {} ({session})", n.author.login);
    println!("  {}", authority_line(&n.landing.by));
    for e in &n.evidence {
        println!(
            "  {} {}: {} ({})",
            word(e.kind),
            e.check,
            word(e.result),
            e.source
        );
    }
    if why.source == why::Source::Notes {
        println!("  (from the notes: unsigned, as the ledger said when they were written)");
    }
}

fn authority_line(by: &Authority) -> String {
    match by {
        Authority::Status { login, .. } => {
            format!("landed on {login}'s settled status (unattested)")
        }
        Authority::Merge {
            login: Some(login), ..
        } => format!("merged on GitHub by {login} (unattested)"),
        Authority::Merge { login: None, .. } => "merged on GitHub (unattested)".into(),
    }
}

#[cfg(test)]
mod tests;
