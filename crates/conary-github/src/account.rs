//! The accounts the machine's configuration names, as a login and the
//! numeric id GitHub gave the account. The id says whose a post, review,
//! status or push is; the login is a label, which a rename changes and
//! anyone may register once it's free. Nothing here matches by login.

use std::collections::BTreeSet;
use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

use crate::api::User;

/// One account the configuration names: its login, for people to read, and
/// its id, which is what matches. Neither half is optional: a login alone is
/// text anyone can take.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct Account {
    /// The account's login, as REST spells it (an App's bot is `SLUG[bot]`):
    /// a label for people, never matched.
    #[schemars(extend("x-spender" = false))]
    pub login: String,
    /// The account's numeric id: REST's `user.id`, GraphQL's `databaseId`
    /// (an App's bot's is the App's `accountId`, not its App id). What
    /// matches.
    #[schemars(extend("x-spender" = false))]
    pub id: NonZeroU64,
}

impl Account {
    /// Whether `user` is this account: the same id, whatever its login now.
    pub fn is(&self, user: &User) -> bool {
        user.id == self.id.get()
    }
}

impl std::fmt::Display for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.login, self.id)
    }
}

/// An account on the command line or in an environment list, `LOGIN:ID`: a
/// login can't hold a colon.
impl std::str::FromStr for Account {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        let (login, id) = s
            .rsplit_once(':')
            .ok_or_else(|| format!("{s:?} isn't LOGIN:ID"))?;
        let id = id
            .parse::<NonZeroU64>()
            .map_err(|_| format!("{s:?}: {id:?} isn't an account's numeric id"))?;
        if login.is_empty() || login.contains(':') {
            return Err(format!("{s:?} isn't LOGIN:ID"));
        }
        Ok(Self {
            login: login.into(),
            id,
        })
    }
}

/// The accounts one setting names, matched by id alone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(transparent)]
pub struct Accounts(BTreeSet<Account>);

impl Accounts {
    /// Whether `user` is one of these accounts, by id.
    pub fn holds(&self, user: &User) -> bool {
        self.0.iter().any(|a| a.is(user))
    }
    /// Whether `user` is one of these accounts: a deleted account (`None`)
    /// never is.
    pub fn has(&self, user: Option<&User>) -> bool {
        user.is_some_and(|u| self.holds(u))
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn iter(&self) -> impl Iterator<Item = &Account> {
        self.0.iter()
    }
    pub fn insert(&mut self, account: Account) -> bool {
        self.0.insert(account)
    }
    pub fn remove(&mut self, account: &Account) -> bool {
        self.0.remove(account)
    }
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

impl FromIterator<Account> for Accounts {
    fn from_iter<I: IntoIterator<Item = Account>>(iter: I) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl<const N: usize> From<[Account; N]> for Accounts {
    fn from(accounts: [Account; N]) -> Self {
        accounts.into_iter().collect()
    }
}

#[cfg(test)]
mod tests;
