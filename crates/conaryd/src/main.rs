//! `conaryd`, Conary's daemon: a thin layer over [`conaryd`]'s library.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

use std::sync::Arc;

use conary_core::index::{self, IndexError};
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
/// unset and the default index directory is not writable.
fn open_shared(
    cli: &Cli,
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
    let default_dir = index::resolve_dir(None, &cli.ledger);
    if lazy {
        return Ok(Shared::unopened_indexed(&cli.ledger, &default_dir, key));
    }
    match Shared::opened_indexed(&cli.ledger, &default_dir, key) {
        Ok(shared) => Ok(shared),
        Err(IndexError::Io(_)) => Ok(Shared::opened(&cli.ledger, key)?),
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
