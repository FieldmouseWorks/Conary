//! What the tests running conaryd itself share: a ledger and conaryd, run
//! as a machine runs it.

use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};

use conary_core::Store;
use conary_core::id::ChangeId;
use conary_core::log;
use conary_core::op::{Actor, ActorKind, Body};

/// A ledger in `dir` holding PR 1.
pub fn ledger(dir: &Path) {
    let lock = log::Lock::take(dir).unwrap();
    let key = log::load_or_create_key(&log::key_path(dir)).unwrap();
    log::save_anchor(&lock, None, "c0").unwrap();
    let mut store = Store::open(lock, key, None).unwrap();
    store
        .record(Body::Observe {
            change: ChangeId::new().unwrap(),
            repo: "o/r".parse().unwrap(),
            pr: 1,
            author: Actor {
                kind: ActorKind::Person,
                login: "someone".into(),
                id: None,
                session: None,
            },
        })
        .unwrap();
}

/// conaryd, its log piped, reaching GitHub with no proxy.
pub fn conaryd() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_conaryd"));
    command.stderr(Stdio::piped());
    for proxy in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        command.env_remove(proxy).env_remove(proxy.to_lowercase());
    }
    command
}

/// Kills conaryd however the test ends.
pub struct Daemon(pub Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Daemon {
    /// What conaryd logged, once it has ended.
    pub fn log(&mut self) -> String {
        let mut err = String::new();
        self.0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        err
    }

    /// Panics, with its log, if conaryd has ended.
    pub fn alive(&mut self) {
        if let Some(status) = self.0.try_wait().unwrap() {
            panic!("conaryd stopped ({status}):\n{}", self.log());
        }
    }
}
