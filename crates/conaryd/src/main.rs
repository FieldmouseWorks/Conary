//! `conaryd`, Conary's daemon: a thin layer over [`conaryd`]'s library.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

use std::sync::Arc;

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
    /// Enable verified flow ingress using this machine-owned JSON configuration.
    #[arg(long, env = "CONARY_EVENTS_CONFIG")]
    events_config: Option<PathBuf>,
    /// Answer gate-reuse lookups over HTTP, using this machine-owned JSON
    /// configuration (burrow's docs/CANON.md).
    #[arg(long, env = "CONARY_GATE_REUSE_CONFIG")]
    gate_reuse_config: Option<PathBuf>,
    /// The socket to listen on.
    #[arg(long, env = "CONARY_SOCKET", default_value_os_t = conaryd::default_socket())]
    socket: PathBuf,
}

fn run(cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    let key = log::load_public_key(&log::public_path(&log::key_path(&cli.ledger)))
        .map_err(|e| format!("{e} (has `cn init` set up {}?)", cli.ledger.display()))?;
    // One reader for the socket and the gate-reuse lookup. Beside the flow's
    // worker it's read at the first call: the socket may never be asked, and
    // the worker's passes read the ledger for their own.
    let ledger = Arc::new(if cli.events_config.is_some() {
        Shared::unopened(&cli.ledger, key)
    } else {
        Shared::opened(&cli.ledger, key)?
    });
    let bound = conaryd::bind(&cli.socket)
        .map_err(|e| format!("listening at {}: {e}", cli.socket.display()))?;
    if let Some(path) = &cli.events_config {
        // Read again at each delivery and pass, but for the options that
        // take effect only at a restart, which are these.
        let live = std::sync::Arc::new(
            conary_github::events::Live::open(path).map_err(|e| e.to_string())?,
        );
        let config = live.started();
        let queue = std::sync::Arc::new(
            conary_github::events::Queue::open(&config.data).map_err(|e| e.to_string())?,
        );
        let listed = std::sync::Arc::clone(&live);
        let receiver = conary_github::events::Receiver::open(
            std::fs::read(&config.secret_path)?,
            Box::new(move || listed.repos()),
            &config.data,
        )
        .map_err(|e| e.to_string())?;
        let listener = std::net::TcpListener::bind(config.listen)?;
        let incoming = std::sync::Arc::clone(&queue);
        std::thread::Builder::new().spawn(move || {
            if conaryd::webhook::serve(listener, receiver, incoming).is_err() {
                eprintln!("conaryd: webhook listener stopped");
                std::process::exit(1);
            }
        })?;
        let ledger = cli.ledger.clone();
        std::thread::Builder::new().spawn(move || {
            // A failed pass books its repo's recovery; only a mailbox that
            // can't be written stops the worker.
            if live.run(&ledger, &queue).is_err() {
                eprintln!("conaryd: flow worker stopped: its mailbox can't be written");
                std::process::exit(1);
            }
        })?;
    }
    if let Some(path) = &cli.gate_reuse_config {
        gate_reuse(path, Arc::clone(&ledger))?;
    }
    eprintln!(
        "conaryd: the ledger in {}, at {}",
        cli.ledger.display(),
        cli.socket.display()
    );
    conaryd::serve(&bound.listener, ledger, Limits::default())
}

/// Starts the gate-reuse lookup's listener, reading the ledger with
/// `ledger`, the socket's. The configuration is read again at each lookup,
/// but for the address it binds here.
fn gate_reuse(
    path: &std::path::Path,
    ledger: Arc<Shared>,
) -> Result<(), Box<dyn std::error::Error>> {
    let lookup = conary_github::reuse::Lookup::open(path)?;
    let listener = std::net::TcpListener::bind(lookup.started().listen)?;
    std::thread::Builder::new().spawn(move || {
        let served = conaryd::reuse::serve(listener, move |authorization, body| {
            let ledger = ledger.refresh().map_err(|e| e.to_string());
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
            let ledger = ledger.as_deref().map_err(Clone::clone);
            lookup.answer(ledger, now, authorization, body)
        });
        if served.is_err() {
            eprintln!("conaryd: gate-reuse listener stopped");
            std::process::exit(1);
        }
    })?;
    Ok(())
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
