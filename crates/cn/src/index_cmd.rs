//! `cn index`: inspect, verify, rebuild, and clear `ledger-index.db`.

use clap::Subcommand;

use conary_core::LedgerIndex;
use conary_core::index::{self, Freshness, IndexStatus, IndexVerify};

use crate::{Cli, Result, public_key};

#[derive(clap::Args)]
pub struct IndexArgs {
    /// Emit JSON output (default unless --human is set).
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: IndexCommand,
}

#[derive(Subcommand)]
pub enum IndexCommand {
    /// Show ledger-index.db path, schema version, counts, sizes, and freshness.
    Status,
    /// Force-rebuild ledger-index.db from ops.jsonl.
    Rebuild,
    /// Run PRAGMA integrity_check and verify prefix_blake3, head, and anchor against ops.jsonl.
    Verify,
    /// Remove ledger-index.db and its WAL/SHM sidecars.
    Clear,
}

pub fn run(cli: &Cli, args: &IndexArgs) -> Result<()> {
    let as_json = args.json || !cli.human;
    let ledger_dir = cli.ledger();
    let index_dir = cli.index_dir();
    match &args.command {
        IndexCommand::Status => {
            let key = public_key(cli)?;
            let st = index::status(&index_dir, &ledger_dir, &key);
            if as_json {
                println!("{}", serde_json::to_string(&st)?);
            } else {
                print_status_human(&st);
            }
        }
        IndexCommand::Rebuild => {
            let key = public_key(cli)?;
            let idx = LedgerIndex::open(&ledger_dir, &index_dir, key)?;
            let st = idx.rebuild()?;
            if as_json {
                println!("{}", serde_json::to_string(&st)?);
            } else {
                print_status_human(&st);
            }
        }
        IndexCommand::Verify => {
            let key = public_key(cli)?;
            let v = index::verify(&index_dir, &ledger_dir, &key);
            if as_json {
                println!("{}", serde_json::to_string(&v)?);
            } else {
                print_verify_human(&v);
            }
            if !v.ok {
                return Err("ledger index verification failed".into());
            }
        }
        IndexCommand::Clear => {
            let cleared = index::clear(&index_dir)?;
            if as_json {
                println!("{}", serde_json::to_string(&cleared)?);
            } else if cleared.removed {
                println!("removed {}", cleared.path.display());
            } else {
                println!("no index at {}", cleared.path.display());
            }
        }
    }
    Ok(())
}

fn freshness_word(f: Freshness) -> &'static str {
    match f {
        Freshness::Fresh => "fresh",
        Freshness::Stale => "stale",
        Freshness::Missing => "missing",
        Freshness::Corrupt => "corrupt",
    }
}

fn print_status_human(st: &IndexStatus) {
    println!("path: {}", st.path.display());
    println!("freshness: {}", freshness_word(st.freshness));
    if let Some(v) = st.user_version {
        println!("user_version: {v}");
    }
    if let Some(seq) = st.head_seq {
        let head = st.head_op_id.as_deref().unwrap_or("none");
        println!("head: seq {seq} ({head})");
    }
    if let Some(off) = st.byte_offset {
        println!("byte_offset: {off}");
    }
    if let (Some(c), Some(o), Some(cand)) = (st.changes, st.ops, st.candidates) {
        println!("counts: {c} changes, {o} ops, {cand} candidates");
    }
    println!("size: {} B db, {} B wal", st.db_bytes, st.wal_bytes);
}

fn print_verify_human(v: &IndexVerify) {
    println!("path: {}", v.path.display());
    println!("ok: {}", v.ok);
    println!("integrity_check: {}", v.integrity_check);
    println!(
        "checks: schema={} prefix={} head={} anchor={} freshness={}",
        v.schema_ok,
        v.prefix_ok,
        v.head_ok,
        v.anchor_ok,
        freshness_word(v.freshness)
    );
    for detail in &v.details {
        println!("  - {detail}");
    }
}
