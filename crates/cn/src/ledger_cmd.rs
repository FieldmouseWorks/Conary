//! `cn ledger`: the op log's sealed segments, listed, and its active log
//! rotated by hand. A writer rotates on its own once the active log holds
//! 64 MiB or 100,000 ops; rotating adds no op, so the anchor on GitHub
//! doesn't move.

use std::fs;

use clap::Subcommand;
use serde_json::json;

use conary_core::Store;
use conary_core::log::{self, Lock, Manifest};

use crate::{Cli, Result, ledger_access};

#[derive(Subcommand)]
pub enum LedgerCommand {
    /// Seal the active log into a segment now, with a signed checkpoint of
    /// the ledger at its last op, and start it again after them. Nothing to
    /// seal, nothing changes. The log must hold the anchor kept beside it.
    Rotate,
    /// The sealed segments, oldest first, each with the checkpoint that
    /// seals it, and the active log after them.
    Segments,
    /// Normalize ownership, modes, and POSIX ACLs on the ledger directory for
    /// USER (intended to run as root before syncing or starting `conaryd`).
    Access {
        /// Local Unix user name that owns the ledger directory.
        user: String,
    },
}

pub fn run(cli: &Cli, command: &LedgerCommand) -> Result<()> {
    let ledger = cli.ledger();
    match command {
        LedgerCommand::Rotate => {
            let key = log::load_signing_key(&log::key_path(&ledger))?;
            let public = key.verifying_key();
            let lock = Lock::take(&ledger)?;
            let anchor = log::load_anchor(&ledger)?;
            let mut store = Store::open(lock, key, anchor)?;
            let sealed = store.rotate()?;
            let manifest = Manifest::load(&ledger, &public)?;
            let segment = sealed.as_ref().and_then(|s| {
                manifest
                    .as_ref()?
                    .segments
                    .iter()
                    .find(|seg| seg.last_seq == s.header.seq)
                    .cloned()
            });
            if cli.human {
                match &segment {
                    Some(s) => println!(
                        "sealed ops {} to {} in {}, the ledger at op {} in {}",
                        s.first_seq,
                        s.last_seq,
                        s.file,
                        s.last_seq,
                        sealed.as_ref().map_or("", |c| c.file.as_str())
                    ),
                    None => println!("nothing to seal: the active log holds no op"),
                }
            } else {
                println!(
                    "{}",
                    json!({"segment": segment, "checkpoint": sealed.map(|c| c.file)})
                );
            }
        }
        LedgerCommand::Segments => {
            let key = log::load_public_key(&log::public_path(&log::key_path(&ledger)))?;
            let manifest = Manifest::load(&ledger, &key)?;
            let (segments, checkpoints) = manifest
                .map(|m| (m.segments, m.checkpoints))
                .unwrap_or_default();
            let active = fs::metadata(log::log_path(&ledger)).map_or(0, |m| m.len());
            let sealed = segments.last().map_or(0, |s| s.last_seq);
            if cli.human {
                for (s, c) in segments.iter().zip(&checkpoints) {
                    let size = fs::metadata(ledger.join(&s.file)).map_or(0, |m| m.len());
                    println!(
                        "{}: ops {} to {}, {} bytes ({size} compressed), at {} to {}, sealed by {}",
                        s.file, s.first_seq, s.last_seq, s.bytes, s.min_at, s.max_at, c.file
                    );
                }
                println!("ops.jsonl: {active} bytes, the ops after op {sealed}");
            } else {
                let listed: Vec<_> = segments
                    .iter()
                    .zip(&checkpoints)
                    .map(|(s, c)| {
                        let size = fs::metadata(ledger.join(&s.file)).map_or(0, |m| m.len());
                        json!({"segment": s, "compressed": size, "checkpoint": c.file})
                    })
                    .collect();
                println!(
                    "{}",
                    json!({"segments": listed,
                           "active": {"file": "ops.jsonl", "bytes": active, "after": sealed}})
                );
            }
        }
        LedgerCommand::Access { user } => {
            let passwd =
                fs::read_to_string("/etc/passwd").map_err(|e| format!("/etc/passwd: {e}"))?;
            let owner =
                ledger_access::uid_of(&passwd, user).ok_or_else(|| format!("no user {user}"))?;
            let failed =
                ledger_access::set(&ledger, &ledger_access::Access { owner }, &mut |line| {
                    eprintln!("{line}")
                });
            if failed {
                return Err(format!("failed to normalize access on {}", ledger.display()).into());
            }
            if cli.human {
                println!(
                    "{}: normalized access for {user} (uid {owner})",
                    ledger.display()
                );
            } else {
                println!(
                    "{}",
                    json!({"dir": ledger.display().to_string(), "user": user, "uid": owner})
                );
            }
        }
    }
    Ok(())
}
