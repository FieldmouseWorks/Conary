//! The simulated GitHub's accounts. Each login it's asked about is an account
//! of its own, with an id of its own ([`id`]), and a rename
//! ([`Hub::rename`]) is GitHub's: every answer since shows the account's new
//! login beside the id it always had, on what it posted before as on what it
//! posts after. Commit emails are the one place an old login stays, as
//! git's commits are never rewritten.

use std::num::NonZeroU64;

use serde_json::Value;

use super::{Hub, World};
use crate::account::Account;
use crate::api::User;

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

/// The account made with `login`, as REST shows it: a `Bot` when its login
/// is an App's, `SLUG[bot]`.
pub(crate) fn user(login: &str) -> User {
    User {
        login: login.into(),
        id: id(login),
        kind: if login.ends_with("[bot]") {
            "Bot"
        } else {
            "User"
        }
        .into(),
    }
}

impl World {
    /// `v` as GitHub shows it now: every account in it under its login now.
    pub(super) fn shown(&self, v: &Value) -> Value {
        let mut v = v.clone();
        if !self.renamed.is_empty() {
            self.rename_in(&mut v);
        }
        v
    }

    fn rename_in(&self, v: &mut Value) {
        match v {
            Value::Object(o) => {
                if let (Some(Value::String(_)), Some(id)) =
                    (o.get("login"), o.get("id").and_then(Value::as_u64))
                    && let Some(now) = self.renamed.get(&id)
                {
                    o.insert("login".into(), now.clone().into());
                }
                o.values_mut().for_each(|v| self.rename_in(v));
            }
            Value::Array(a) => a.iter_mut().for_each(|v| self.rename_in(v)),
            _ => {}
        }
    }

    /// `user` as GitHub shows it now, under its login now.
    pub(super) fn shown_user(&self, user: &User) -> User {
        let mut user = user.clone();
        if let Some(now) = self.renamed.get(&user.id) {
            user.login.clone_from(now);
        }
        user
    }
}

impl Hub {
    /// Renames the account made with `from` to `to`, as GitHub does: its id
    /// stays, and every answer from now on shows it as `to`.
    pub(crate) fn rename(&self, from: &str, to: &str) {
        self.world.borrow_mut().renamed.insert(id(from), to.into());
    }
}

/// Makes `v`, an account in one of GitHub's answers, the account made with
/// `login`: its login and its id both, as another account's would be.
pub(crate) fn as_account(v: &mut Value, login: &str) {
    v["login"] = login.into();
    v["id"] = id(login).into();
}
