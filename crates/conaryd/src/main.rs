//! `conaryd`, Conary's daemon: a thin layer over [`conaryd`]'s library.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

use std::sync::Arc;

use conary_core::index;
use conary_core::log;
use conaryd::{Limits, Shared};

#[derive(Parser)]
#[command(
    name = "conaryd",
    about = "conaryd: the ledger's calls, served over a Unix socket"
)]
struct Cli {
    /// The ledger's directory.
    #[arg(long, env = "CONARY_LEDGER", default_value_os_t = log::default_dir())]
    ledger: PathBuf,
    /// Run the flow, with verified flow ingress, using this machine-owned
    /// JSON configuration, instead of serving the socket.
    #[arg(long, env = "CONARY_EVENTS_CONFIG")]
    events_config: Option<PathBuf>,
    /// Answer gate-reuse lookups over HTTP, using this machine-owned JSON
    /// configuration (burrow's docs/CANON.md), instead of serving the
    /// socket.
    #[arg(long, env = "CONARY_GATE_REUSE_CONFIG")]
    gate_reuse_config: Option<PathBuf>,
    /// The socket to listen on, when conaryd runs neither the flow nor the
    /// gate-reuse lookup; ignored when it does.
    #[arg(long, env = "CONARY_SOCKET", default_value_os_t = conaryd::default_socket())]
    socket: PathBuf,
    /// Where the flow keeps `cache.db`, GitHub's answers, for a place no
    /// backup reads (default: `cache` in the events configuration's
    /// `data`). Read once, as it starts.
    #[arg(long, env = "CONARY_CACHE_DIR")]
    cache_dir: Option<PathBuf>,
    /// Dedicated directory for `ledger-index.db`, the rebuildable SQLite WAL
    /// index over `ops.jsonl` (default: `$CACHE_DIRECTORY/ledger-index` or a
    /// per-consumer cache directory).
    #[arg(long, env = "CONARY_INDEX_DIR")]
    index_dir: Option<PathBuf>,
}

/// Opens a shared ledger handle backed by `LedgerIndex` (zero in-memory
/// `Ledger`), falling back to in-memory `Reader` only when `--index-dir` is
/// unset and the default index directory is not writable (both eager and lazy).
fn open_shared(
    cli: &Cli,
    key: ed25519_dalek::VerifyingKey,
    lazy: bool,
) -> Result<Shared, Box<dyn std::error::Error>> {
    let default_dir = index::resolve_dir(None, &cli.ledger);
    open_shared_at(cli, &default_dir, key, lazy)
}

fn open_shared_at(
    cli: &Cli,
    default_dir: &std::path::Path,
    key: ed25519_dalek::VerifyingKey,
    lazy: bool,
) -> Result<Shared, Box<dyn std::error::Error>> {
    if let Some(dir) = &cli.index_dir {
        return if lazy {
            Ok(Shared::unopened_indexed(&cli.ledger, dir, key))
        } else {
            Ok(Shared::opened_indexed(&cli.ledger, dir, key)?)
        };
    }
    if lazy {
        return Ok(Shared::unopened_indexed_or_memory(
            &cli.ledger,
            default_dir,
            key,
        ));
    }
    match Shared::opened_indexed(&cli.ledger, default_dir, key) {
        Ok(shared) => Ok(shared),
        Err(e) if e.is_storage_unavailable() => Ok(Shared::opened(&cli.ledger, key)?),
        Err(e) => Err(e.into()),
    }
}

/// One role a conaryd runs: the ledger's socket, or the flow and the
/// gate-reuse lookup, which have no socket. Whatever stops a role's work
/// stops the process, so its service manager starts it again: none is left
/// running with its work gone.
fn run(cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    if cli.events_config.is_none() && cli.gate_reuse_config.is_none() {
        let key = public_key(cli)?;
        let ledger = Arc::new(open_shared(cli, key, false)?);
        let bound = conaryd::bind(&cli.socket)
            .map_err(|e| format!("listening at {}: {e}", cli.socket.display()))?;
        eprintln!(
            "conaryd: the ledger in {}, at {}",
            cli.ledger.display(),
            cli.socket.display()
        );
        conaryd::serve(&bound.listener, ledger, Limits::default());
    }
    let reuse = match &cli.gate_reuse_config {
        Some(path) => {
            let key = public_key(cli)?;
            // Beside the flow's worker the lookup reads the ledger at its
            // first call: the worker's passes read the ledger for their
            // own.
            let ledger = Arc::new(open_shared(cli, key, cli.events_config.is_some())?);
            Some(gate_reuse(path, ledger)?)
        }
        None => None,
    };
    if let Some(path) = &cli.events_config {
        return flow(path, &cli.ledger, cli.cache_dir.as_deref());
    }
    match reuse.map(std::thread::JoinHandle::join) {
        Some(Ok(())) | None => Err("the gate-reuse listener stopped".into()),
        Some(Err(_)) => Err("the gate-reuse listener panicked".into()),
    }
}

/// The ledger's public key, which every role but the flow's reads with.
fn public_key(cli: &Cli) -> Result<ed25519_dalek::VerifyingKey, Box<dyn std::error::Error>> {
    log::load_public_key(&log::public_path(&log::key_path(&cli.ledger)))
        .map_err(|e| format!("{e} (has `cn init` set up {}?)", cli.ledger.display()).into())
}

/// Runs the flow: the webhook listener on a thread of its own, the worker
/// on this one, until either stops, which ends conaryd.
fn flow(
    path: &std::path::Path,
    ledger: &std::path::Path,
    cache_dir: Option<&std::path::Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Read again at each delivery and pass, but for the options that
    // take effect only at a restart, which are these.
    let live = Arc::new(conary_github::events::Live::open(path).map_err(|e| e.to_string())?);
    let config = live.started();
    let queue =
        Arc::new(conary_github::events::Queue::open(&config.data).map_err(|e| e.to_string())?);
    let listed = Arc::clone(&live);
    let receiver = conary_github::events::Receiver::open(
        std::fs::read(&config.secret_path)?,
        Box::new(move || listed.repos()),
        &config.data,
    )
    .map_err(|e| e.to_string())?;
    let listener = std::net::TcpListener::bind(config.listen)?;
    let incoming = Arc::clone(&queue);
    std::thread::Builder::new().spawn(move || {
        let served = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            conaryd::webhook::serve(listener, receiver, incoming)
        }));
        if !matches!(served, Ok(Ok(()))) {
            eprintln!("conaryd: webhook listener stopped");
            std::process::exit(1);
        }
    })?;
    // A failed pass, or one that panicked, books its repo's recovery; only
    // a mailbox that can't be written, or a panic past a pass, stops the
    // worker, and with it conaryd. Not the error's text, which a pass's
    // panic or a token command's output could carry.
    match live.run(ledger, cache_dir, &queue) {
        Ok(never) => match never {},
        Err(e) if e.is::<conary_github::events::Panicked>() => {
            Err("flow worker stopped: it panicked past a pass".into())
        }
        Err(_) => Err("flow worker stopped: its mailbox can't be written".into()),
    }
}

/// Starts the gate-reuse lookup's listener, reading the ledger with
/// `ledger`. The configuration is read again at each lookup, but for the
/// address it binds here. Its listener's thread ends only by stopping
/// conaryd.
fn gate_reuse(
    path: &std::path::Path,
    ledger: Arc<Shared>,
) -> Result<std::thread::JoinHandle<()>, Box<dyn std::error::Error>> {
    let lookup = conary_github::reuse::Lookup::open(path)?;
    let listener = std::net::TcpListener::bind(lookup.started().listen)?;
    Ok(std::thread::Builder::new().spawn(move || {
        let served = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            conaryd::reuse::serve(listener, move |authorization, body| {
                let candidates = ledger.candidates();
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
                let candidates = candidates.as_ref().map_err(Clone::clone);
                lookup.answer(candidates, now, authorization, body)
            })
        }));
        if !matches!(served, Ok(Ok(()))) {
            eprintln!("conaryd: gate-reuse listener stopped");
            std::process::exit(1);
        }
    })?)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("conaryd: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use conary_core::CandidateLookup;
    use conary_core::Store;
    use conary_core::id::{CandidateId, ChangeId, CommitId, RevisionId, TreeId};
    use conary_core::op::{Actor, ActorKind, Body, Member};

    fn commit(c: &str) -> CommitId {
        c.repeat(40 / c.len()).parse().unwrap()
    }

    fn tree(c: &str) -> TreeId {
        c.repeat(40 / c.len()).parse().unwrap()
    }

    fn seed(dir: &std::path::Path) -> ed25519_dalek::VerifyingKey {
        let lock = log::Lock::take(dir).unwrap();
        let key = log::load_or_create_key(&log::key_path(dir)).unwrap();
        let public = key.verifying_key();
        log::save_anchor(&lock, None, "c0").unwrap();
        let mut store = Store::open(lock, key, None).unwrap();
        let c1 = ChangeId::new().unwrap();
        let rev = RevisionId::new(&commit("1"), &commit("2"));
        let cand = CandidateId::new().unwrap();
        for (i, body) in [
            Body::Observe {
                change: c1,
                repo: "example/project".parse().unwrap(),
                pr: 1,
                author: Actor {
                    kind: ActorKind::Agent,
                    login: "alice".into(),
                    id: None,
                    session: None,
                },
            },
            Body::Revision {
                change: c1,
                base: commit("1"),
                head: commit("2"),
            },
            Body::Join {
                change: c1,
                revision: rev,
                alone: false,
                raised: Vec::new(),
            },
            Body::Candidate {
                candidate: cand,
                repo: "example/project".parse().unwrap(),
                trunk: "main".into(),
                base: commit("1"),
                changes: vec![Member {
                    change: c1,
                    revision: rev,
                }],
                commit: commit("c"),
                tree: tree("7"),
                of: None,
            },
        ]
        .into_iter()
        .enumerate()
        {
            store.record_at(body, 1_000 + i as i64).unwrap();
        }
        let head = store.head();
        log::save_anchor(store.writer().unwrap().lock(), head, "c1").unwrap();
        public
    }

    fn test_cli(ledger: PathBuf, index_dir: Option<PathBuf>) -> Cli {
        Cli {
            ledger,
            events_config: None,
            gate_reuse_config: None,
            socket: PathBuf::from("/tmp/unused.sock"),
            cache_dir: None,
            index_dir,
        }
    }

    #[test]
    fn lazy_default_index_falls_back_to_memory_when_unwritable_but_explicit_fails() {
        let dir = tempfile::tempdir().unwrap();
        let ledger_dir = dir.path().join("ledger");
        let public = seed(&ledger_dir);
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"file").unwrap();
        let unwritable = blocker.join("ledger-index");
        let repo: conary_core::op::Repo = "example/project".parse().unwrap();

        // Lazy default path (e.g., --events-config + --gate-reuse-config without --index-dir):
        // defers opening, then falls back cleanly to in-memory Reader on first lookup.
        let cli_default = test_cli(ledger_dir.clone(), None);
        let shared = open_shared_at(&cli_default, &unwritable, public, true).unwrap();
        assert!(!shared.is_open());
        let view = shared.candidates().unwrap();
        assert!(shared.is_open());
        assert!(!shared.is_indexed());
        assert_eq!(
            view.candidate_commits_for_tree(&repo, &"7".repeat(40))
                .unwrap(),
            vec!["c".repeat(40)]
        );

        // Lazy explicit --index-dir: must return the storage error rather than falling back.
        let cli_explicit = test_cli(ledger_dir, Some(unwritable.clone()));
        let explicit = open_shared_at(&cli_explicit, &unwritable, public, true).unwrap();
        assert!(!explicit.is_open());
        assert!(explicit.candidates().is_err());
        assert!(!explicit.is_open());
    }
}
