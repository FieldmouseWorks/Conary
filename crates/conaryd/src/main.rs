//! `conaryd`, Conary's daemon: a thin layer over [`conaryd`]'s library.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

use std::sync::Arc;

use conary_core::index;
use conary_core::log;
use conaryd::signal::{self, Stop};
use conaryd::{Limits, Shared};

#[derive(Parser)]
#[command(
    name = "conaryd",
    version,
    about = "conaryd: the ledger's calls, served over a Unix socket"
)]
struct Cli {
    /// The ledger's directory.
    #[arg(long, env = "CONARY_LEDGER", default_value_os_t = log::default_dir())]
    ledger: PathBuf,
    /// The socket to listen on.
    #[arg(long, env = "CONARY_SOCKET", default_value_os_t = conaryd::default_socket())]
    socket: PathBuf,
    /// Dedicated directory for `ledger-index.db`, the rebuildable SQLite WAL
    /// index over the op log (default: `$CACHE_DIRECTORY/ledger-index` or a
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
        Ok(Shared::unopened_indexed_or_memory(
            &cli.ledger,
            default_dir,
            key,
        ))
    } else {
        Ok(Shared::opened_indexed_or_memory(
            &cli.ledger,
            default_dir,
            key,
        )?)
    }
}

/// Serves the ledger's Unix socket until `stop` is asked.
fn run(cli: &Cli, stop: &Stop) -> Result<(), Box<dyn std::error::Error>> {
    let key = public_key(cli)?;
    let ledger = Arc::new(open_shared(cli, key, false)?);
    let bound = conaryd::bind(&cli.socket)
        .map_err(|e| format!("listening at {}: {e}", cli.socket.display()))?;
    eprintln!(
        "conaryd: the ledger in {}, at {}",
        cli.ledger.display(),
        cli.socket.display()
    );
    conaryd::serve(&bound.listener, ledger, Limits::default(), stop)
        .map_err(|e| format!("serving at {}: {e}", cli.socket.display()))?;
    Ok(())
}

/// The ledger's public key.
fn public_key(cli: &Cli) -> Result<ed25519_dalek::VerifyingKey, Box<dyn std::error::Error>> {
    log::load_public_key(&log::public_path(&log::key_path(&cli.ledger)))
        .map_err(|e| format!("{e} (has `cn init` set up {}?)", cli.ledger.display()).into())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let stop = match signal::on_signals() {
        Ok(stop) => stop,
        Err(e) => {
            eprintln!("conaryd: handling SIGTERM and SIGINT: {e}");
            return ExitCode::FAILURE;
        }
    };
    match run(&cli, &stop) {
        Ok(()) => {
            eprintln!("conaryd: stopped");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("conaryd: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
            socket: PathBuf::from("/tmp/unused.sock"),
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

        // Lazy default path: defers opening, then falls back cleanly to
        // in-memory Reader on the first RPC call when storage is unavailable.
        let cli_default = test_cli(ledger_dir.clone(), None);
        let shared = open_shared_at(&cli_default, &unwritable, public, true).unwrap();
        assert!(!shared.is_open());
        let changes = shared
            .answer_rpc(None, "change.list", &serde_json::json!({}))
            .unwrap();
        assert!(shared.is_open());
        assert!(!shared.is_indexed());
        assert_eq!(changes.as_array().unwrap().len(), 1);

        // Lazy explicit --index-dir: must return the storage error rather than falling back.
        let cli_explicit = test_cli(ledger_dir, Some(unwritable.clone()));
        let explicit = open_shared_at(&cli_explicit, &unwritable, public, true).unwrap();
        assert!(!explicit.is_open());
        assert!(
            explicit
                .answer_rpc(None, "change.list", &serde_json::json!({}))
                .is_err()
        );
        assert!(!explicit.is_open());
    }
}
