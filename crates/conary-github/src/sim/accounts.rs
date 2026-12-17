//! The simulated GitHub's accounts. Each login it's asked about is an account
//! of its own, with an id of its own ([`id`]), and a rename
//! ([`Hub::rename`]) is GitHub's: every answer since shows the account's new
//! login beside the id it always had, on what it posted before as on what it
//! posts after. Commit emails are the one place an old login stays, as
//! git's commits are never rewritten.

use std::num::NonZeroU64;

use serde_json::Value;

use super::World;
use crate::account::Account;

/// The ids GitHub gave the accounts its recorded answers show, so what the
/// simulated GitHub says of them agrees with what the real one said.
const RECORDED: [(&str, u64); 2] = [
    (super::CONNECTOR, 199_175_422),
    (super::STEWARD, 349_526_397),
];

/// The id GitHub gave the account made with `login`: its own for each login,
/// the same in every run, and kept through a rename.
pub(crate) fn id(login: &str) -> u64 {
    if let Some((_, id)) = RECORDED.iter().find(|(l, _)| *l == login) {
        return *id;
    }
    // FNV-1a, kept within a JSON number's exact range and never zero.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in login.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    (h >> 11).max(1)
}

/// The account made with `login`, as the machine's configuration names it.
pub(crate) fn account(login: &str) -> Account {
    Account {
        login: login.into(),
        id: NonZeroU64::new(id(login)).expect("never zero"),
    }
}

impl World {
    /// `v` as GitHub shows it now.
    pub(super) fn shown(&self, v: &Value) -> Value {
        v.clone()
    }
}
