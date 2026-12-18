//! The simulated GitHub's repositories, with their branches and PRs. A
//! repository is found by its name in any case, as GitHub finds it.
use std::collections::btree_map;

use super::*;

/// A repository's name in its one spelling for simulator maps and filters:
/// GitHub ignores case in a repository's name, so every spelling of one
/// repository is one key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct RepoKey(String);

impl RepoKey {
    pub(super) fn new(repo: &str) -> Self {
        Self(repo.to_ascii_lowercase())
    }

    pub(super) fn matches(&self, repo: &str) -> bool {
        self.0.eq_ignore_ascii_case(repo)
    }
}

/// Every repository, by its name in its one spelling: GitHub ignores case
/// in a repository's name, so a lookup in any case finds it.
#[derive(Clone, Default)]
pub(super) struct Repos(BTreeMap<RepoKey, Repo>);

impl Repos {
    pub(super) fn get(&self, repo: &str) -> Option<&Repo> {
        self.0.get(&RepoKey::new(repo))
    }

    pub(super) fn get_mut(&mut self, repo: &str) -> Option<&mut Repo> {
        self.0.get_mut(&RepoKey::new(repo))
    }

    pub(super) fn entry(&mut self, repo: &str) -> btree_map::Entry<'_, RepoKey, Repo> {
        self.0.entry(RepoKey::new(repo))
    }
}

impl std::ops::Index<&str> for Repos {
    type Output = Repo;

    fn index(&self, repo: &str) -> &Repo {
        self.get(repo).unwrap_or_else(|| panic!("no repo {repo}"))
    }
}

#[derive(Clone, Default)]
pub(super) struct Repo {
    pub(super) default: String,
    pub(super) branches: BTreeMap<String, String>,
    /// PRs as GitHub's REST API shows them, by number.
    pub(super) pulls: BTreeMap<u64, Value>,
    /// Reviews as GitHub's REST API shows them.
    pub(super) reviews: HashMap<u64, Vec<Value>>,
    pub(super) comments: HashMap<u64, Vec<Value>>,
    /// Each PR's timeline events, oldest first.
    pub(super) timeline: HashMap<u64, Vec<Value>>,
    /// The PRs each commit is linked to: a PR's merge links its commit.
    pub(super) linked: HashMap<String, Vec<u64>>,
}

impl Hub {
    // Branches.

    pub(crate) fn default_of(&self, repo: &str) -> String {
        self.world.borrow().repos[repo].default.clone()
    }

    pub(crate) fn branch_at(&self, repo: &str, name: &str) -> Option<String> {
        self.world.borrow().repos[repo].branches.get(name).cloned()
    }

    /// Points branch `name` at `sha`, made or moved.
    pub(crate) fn set_branch(&self, repo: &str, name: &str, sha: &str) {
        self.world
            .borrow_mut()
            .repos
            .get_mut(repo)
            .unwrap()
            .branches
            .insert(name.into(), sha.into());
    }

    pub(crate) fn remove_branch(&self, repo: &str, name: &str) -> Option<String> {
        self.world
            .borrow_mut()
            .repos
            .get_mut(repo)
            .unwrap()
            .branches
            .remove(name)
    }

    /// Every branch's name.
    pub(crate) fn names(&self, repo: &str) -> Vec<String> {
        self.world.borrow().repos[repo]
            .branches
            .keys()
            .cloned()
            .collect()
    }

    /// The patches branch `name` holds.
    pub(crate) fn held(&self, repo: &str, name: &str) -> Vec<String> {
        self.holding(&self.branch_at(repo, name).unwrap())
    }

    /// Every merge made in `repo`, as (branch, head).
    pub(crate) fn merges(&self, repo: &str) -> Vec<(String, String)> {
        self.world
            .borrow()
            .merges
            .iter()
            .filter(|m| m.0.matches(repo))
            .map(|m| (m.1.clone(), m.2.clone()))
            .collect()
    }

    // PRs.

    /// Opens PR `number` in `repo` onto its default branch, at a head of
    /// its own patch (named for the head) on the branch's tip, unless
    /// `head` is a commit already: settled by the steward there.
    pub(crate) fn pr(&self, repo: &str, number: u64, head: &str) {
        let base = self.default_of(repo);
        let tip = self.branch_at(repo, &base).unwrap();
        if !self.world.borrow().commits.contains_key(head) {
            self.change(head, &tip, head);
        }
        let mut p = fixtures::pull();
        p["number"] = json!(number);
        p["state"] = json!("open");
        p["title"] = json!("remi: a change");
        p["body"] = json!("");
        p["user"] = fixtures::user("TusanHomichi", "User");
        p["created_at"] = json!(self.now());
        p["merged"] = json!(false);
        p["merged_at"] = Value::Null;
        p["merged_by"] = Value::Null;
        p["merge_commit_sha"] = Value::Null;
        p["base"]["ref"] = json!(base);
        p["base"]["sha"] = json!(tip);
        p["base"]["repo"]["full_name"] = json!(repo);
        p["base"]["repo"]["default_branch"] = json!(base);
        p["head"]["ref"] = json!(HEAD_REF);
        p["head"]["sha"] = json!(head);
        p["head"]["repo"]["full_name"] = json!(repo);
        p["labels"] = json!([]);
        self.repo_mut(repo, |r| {
            r.pulls.insert(number, p);
        });
        self.settle(head);
    }

    pub(super) fn repo_mut<T>(&self, repo: &str, f: impl FnOnce(&mut Repo) -> T) -> T {
        f(self.world.borrow_mut().repos.get_mut(repo).unwrap())
    }

    /// PR `number` as GitHub's REST API shows it.
    pub(crate) fn pull_json(&self, repo: &str, number: u64) -> Value {
        self.world.borrow().repos[repo].pulls[&number].clone()
    }

    /// Every PR in `repo`, by number.
    pub(crate) fn pull_numbers(&self, repo: &str) -> Vec<u64> {
        self.world.borrow().repos[repo]
            .pulls
            .keys()
            .copied()
            .collect()
    }

    /// Changes what GitHub shows of PR `number`.
    pub(crate) fn edit_pull(&self, repo: &str, number: u64, f: impl FnOnce(&mut Value)) {
        self.repo_mut(repo, |r| f(r.pulls.get_mut(&number).unwrap()));
    }

    /// GitHub lists exactly `prs` in `repo`, as a test writes its answers.
    pub(crate) fn put_pulls(&self, repo: &str, prs: impl IntoIterator<Item = Value>) {
        self.repo_mut(repo, |r| r.pulls.clear());
        for pr in prs {
            self.put_pull(repo, pr);
        }
    }

    /// Puts PR `pr` in `repo`, as a test writes GitHub's answer.
    pub(crate) fn put_pull(&self, repo: &str, pr: Value) {
        let number = pr["number"].as_u64().unwrap();
        self.repo_mut(repo, |r| {
            r.pulls.insert(number, pr);
        });
    }

    /// The head PR `number` is at.
    pub(crate) fn head_of(&self, repo: &str, number: u64) -> String {
        self.pull_json(repo, number)["head"]["sha"]
            .as_str()
            .unwrap()
            .into()
    }

    /// Pushes `sha` to PR `number`, in place of its head: a commit of its
    /// own patch where the old head forked, unless it's a commit already.
    /// Its old head's statuses stay with the old head.
    pub(crate) fn push(&self, repo: &str, number: u64, sha: &str) {
        let old = self.head_of(repo, number);
        if !self.world.borrow().commits.contains_key(sha) {
            let fork = self.parent(&old);
            self.change(sha, &fork, sha);
        }
        self.edit_pull(repo, number, |p| p["head"]["sha"] = json!(sha));
    }

    /// PR `number`'s labels are `labels`, each it didn't have put on by a
    /// person.
    pub(crate) fn label(&self, repo: &str, number: u64, labels: &[&str]) {
        self.label_as(repo, number, labels, ("owner", "User"));
    }

    /// PR `number`'s labels are `labels`, each it didn't have put on by
    /// `by`, a login and its kind (`User` or `Bot`), on its timeline.
    pub(crate) fn label_as(&self, repo: &str, number: u64, labels: &[&str], by: (&str, &str)) {
        let at = self.now();
        self.repo_mut(repo, |r| {
            let p = r.pulls.get_mut(&number).unwrap();
            for l in labels {
                if !p["labels"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["name"] == *l)
                {
                    let mut e = fixtures::labeled();
                    e["actor"] = fixtures::user(by.0, by.1);
                    e["label"]["name"] = json!(l);
                    e["created_at"] = json!(at);
                    r.timeline.entry(number).or_default().push(e);
                }
            }
            let labels: Vec<Value> = labels.iter().map(|l| json!({"name": l})).collect();
            p["labels"] = json!(labels);
        });
    }

    /// PR `number` closes or reopens: `state` is `closed` or `open`.
    pub(crate) fn turn(&self, repo: &str, number: u64, state: &str) {
        let event = if state == "open" {
            "reopened"
        } else {
            "closed"
        };
        self.edit_pull(repo, number, |p| p["state"] = json!(state));
        self.happened(repo, number, event);
    }

    pub(crate) fn close(&self, repo: &str, number: u64) {
        self.turn(repo, number, "closed");
    }

    pub(crate) fn reopen(&self, repo: &str, number: u64) {
        self.turn(repo, number, "open");
    }

    /// Something happens on PR `number`'s timeline now.
    pub(crate) fn happened(&self, repo: &str, number: u64, event: &str) {
        let mut e = fixtures::event();
        e["event"] = json!(event);
        e["commit_id"] = Value::Null;
        e["created_at"] = json!(self.now());
        self.repo_mut(repo, |r| r.timeline.entry(number).or_default().push(e));
    }

    /// PR `number`'s timeline is these events, as (time, event), oldest
    /// first.
    pub(crate) fn put_timeline(&self, repo: &str, number: u64, events: &[(&str, &str)]) {
        self.repo_mut(repo, |r| r.timeline.remove(&number));
        for (at, event) in events {
            self.put_event(repo, number, event, at);
        }
    }

    /// Puts an event GitHub's API sent on PR `number`'s timeline.
    pub(crate) fn put_event(&self, repo: &str, number: u64, event: &str, at: &str) {
        let mut e = fixtures::event();
        e["event"] = json!(event);
        e["commit_id"] = Value::Null;
        e["created_at"] = json!(at);
        self.repo_mut(repo, |r| r.timeline.entry(number).or_default().push(e));
    }

    /// Lands PR `number` as the steward does: settled at its head, then
    /// squashed onto its base branch. Trunk's new tip.
    pub(crate) fn steward_lands(&self, repo: &str, number: u64) -> String {
        let head = self.head_of(repo, number);
        self.settle(&head);
        let p = self.pull_json(repo, number);
        let title = p["title"].as_str().unwrap().trim();
        let message = format!("{title} (#{number})");
        match self.squash(repo, number, &head, &message) {
            Ok(sha) => sha,
            Err(why) => panic!("#{number} won't land: {why}"),
        }
    }

    /// Links commit `sha` to PRs `prs`, as GitHub does a merge's.
    pub(crate) fn link(&self, repo: &str, sha: &str, prs: &[u64]) {
        self.repo_mut(repo, |r| {
            r.linked.insert(sha.into(), prs.to_vec());
        });
    }

    /// Puts raw timeline events for PR `number`, as a test writes GitHub's answer.
    pub(crate) fn put_timeline_events(&self, repo: &str, number: u64, events: Value) {
        let events = events.as_array().unwrap().clone();
        self.repo_mut(repo, |r| {
            r.timeline.insert(number, events);
        });
    }

    /// Reviews of PR `number`, as a test writes GitHub's answer.
    pub(crate) fn put_reviews(&self, repo: &str, number: u64, reviews: Value) {
        let reviews = reviews.as_array().unwrap().clone();
        self.repo_mut(repo, |r| {
            r.reviews.insert(number, reviews);
        });
    }

    pub(crate) fn put_comments(&self, repo: &str, number: u64, comments: Value) {
        let comments = comments.as_array().unwrap().clone();
        self.repo_mut(repo, |r| {
            r.comments.insert(number, comments);
        });
    }
}
