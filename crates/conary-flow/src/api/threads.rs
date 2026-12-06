//! A review thread's comment as GitHub's GraphQL answers one, shared by
//! conary-github's client, which reads it, and the simulator, which writes
//! it: who wrote it, by the account's id, and the review it was posted in.
use super::User;
use crate::flow::ThreadComment;
use serde::Deserialize;

/// One comment of a review thread.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadNode {
    author: Option<Account>,
    body: String,
    pull_request_review: Option<ReviewId>,
}
impl ThreadNode {
    /// The id of the review the comment was posted in, if it was.
    pub fn review(&self) -> Option<u64> {
        self.pull_request_review.as_ref().map(|r| r.database_id)
    }
}
impl From<ThreadNode> for ThreadComment {
    fn from(node: ThreadNode) -> Self {
        Self {
            author: node.author.and_then(Account::into_user),
            body: node.body,
        }
    }
}
/// An account as GraphQL answers one. It names an App by its slug alone,
/// which a user's login can be too, so the login says whose it is only
/// beside the type: one without the type doesn't parse. Its `databaseId` is
/// REST's `user.id` (an App's bot's is its bot user's), which is what says
/// whose it is ([`crate::account`]).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Account {
    #[serde(rename = "__typename")]
    kind: String,
    login: String,
    #[serde(default)]
    database_id: Option<u64>,
}
impl Account {
    /// The account as REST names it: its login as REST spells it, and its
    /// id. One GraphQL gives no id for is no one's: it matches no account,
    /// as a deleted one doesn't.
    fn into_user(self) -> Option<User> {
        let id = self.database_id?;
        let login = if self.kind == "Bot" {
            format!("{}[bot]", self.login)
        } else {
            self.login
        };
        Some(User {
            login,
            id,
            kind: self.kind,
        })
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewId {
    database_id: u64,
}
