//! A simulated GitHub, in memory, that the train, undo, class and ingest
//! are tested against, and the landing flow will be (M6, Conary#256): one
//! model of repos, commits, branches, PRs, statuses, check runs and their
//! attestations, behind every trait the code talks to GitHub through.
//!
//! **Commits hold patches.** A commit is its parents and the set of
//! patches its tree holds, and a tree is named by that set alone, so two
//! commits holding the same patches have one tree whatever order they came
//! in, as git's would. A merge is three-way: what either side added to or
//! took from their merge base, together, unless a patch one side changed
//! clashes with a different one the other side changed ([`Hub::clash`]),
//! which conflicts. A revert is a commit of an earlier tree, so merging
//! trunk into it brings what came after and leaves out what it reverts, and
//! a revert of what trunk already took out changes nothing. A PR's head is
//! a commit of its own patch on the branch it forked from; landing one
//! squashes what its head changed since that fork onto its base branch.
//!
//! **GitHub's answers are its own shapes.** What the model makes (a PR, a
//! commit, a status, a check run, a timeline event, a comparison) is built
//! from a response recorded from GitHub's REST API (`sim/fixtures/`), with
//! the model's fields written over it, and parsed by the same types
//! conary-github's REST client parses GitHub's with. An answer a test writes itself
//! (`put_*`) is served as written, so a field it leaves out is one GitHub
//! didn't send.
//!
//! **GitHub misbehaves on cue** ([`faults`]): a call that fails before it
//! does anything, a write whose answer is lost after it's done, a read that
//! answers from a moment ago (GitHub's lag, which is all a delay can show
//! code that waits for nothing), and a race, something else changing
//! GitHub just before a call. Every call is logged with what it asked, so a
//! test can count what was read.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::{Value, json};
use sha1::{Digest, Sha1};

use conary_core::policy::Touched;

use crate::attest::testing;
use crate::train::Mark;
use repos::{Repo, RepoKey, Repos};

mod accounts;
mod anchors;
mod ci;
mod faults;
mod fixtures;
mod flow;
mod flow_write;
mod forge;
mod notes;
mod repos;

pub(crate) use accounts::{account, as_account, id, user};
pub(crate) use faults::{Call, On};

/// conaryd's passes each reaching a simulated GitHub of their own, made new
/// with nothing in it but [`REMI`]: for passes that fail before they ask
/// GitHub anything.
pub(crate) struct Unasked;

impl crate::events::Connect for Unasked {
    type GitHub = Hub;

    fn connect(
        &self,
        _: &crate::events::Runtime,
        _: Option<&crate::Etags>,
        _: &std::sync::Arc<crate::events::Queue>,
    ) -> crate::flow::persist::Result<Hub> {
        Ok(Hub::new(REMI, &"1".repeat(40)))
    }
}

/// An executable at `dir/script` that runs `body` with /bin/sh, for a
/// worker. A child writes it: were it written here, a test on another
/// thread forking at that moment would hold it open for writing until its
/// exec, and running it would fail with ETXTBSY.
pub(crate) fn script(dir: &std::path::Path, body: &str) -> String {
    let script = dir.join("script");
    let written = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(r#"printf '#!/bin/sh\n%s\n' "$1" > "$0" && chmod 755 "$0""#)
        .arg(&script)
        .arg(body)
        .status()
        .unwrap();
    assert!(written.success(), "{written}");
    script.display().to_string()
}

/// The steward's App, whose `review-settled` statuses settle a head.
pub(crate) const STEWARD: &str = "fieldmouseworks-steward[bot]";
/// Codex's GitHub connector, whose posts are the reviewer's word.
pub(crate) const CONNECTOR: &str = "chatgpt-codex-connector[bot]";
/// The flow settings of the machine the tests stand in for: Conary's own
/// defaults name none of these.
pub(crate) fn settings() -> crate::flow::Settings {
    crate::flow::Settings {
        proof_slots: None,
        judge_engines: ["codex".into()].into(),
        review_adapter: crate::flow::ReviewAdapter::Codex,
        review_authors: [account(CONNECTOR)].into(),
        flow_authors: [account(STEWARD)].into(),
        bot_emails: ["49699333+dependabot[bot]@users.noreply.github.com".into()].into(),
        red_fix_branch: "autoland/red-".into(),
        owner_label: Some("needs-peter".into()),
        ..Default::default()
    }
}
/// The repos the tests are about.
pub(crate) const REMI: &str = "FieldmouseWorks/remi";
/// What the runners a job gets to itself are named, then its job's id.
pub(crate) const FRESH: &str = "fresh-remi-";
/// What a patch touches when a test hasn't said.
const SOME_FILE: &str = "src/lib.rs";
/// The ref every PR's head is on, unless a test opens it from a branch.
const HEAD_REF: &str = "claude/x";

/// The simulated GitHub. Every read and write goes through its traits'
/// impls ([`forge`]); tests set it up and look inside through the methods
/// here.
pub(crate) struct Hub {
    world: RefCell<World>,
    faults: faults::Faults,
    /// Every call asked of it, with its arguments, in order.
    log: RefCell<Vec<(Call, Vec<String>)>>,
    /// The tick a clock reads: each thing that happens takes one.
    clock: Cell<u64>,
}

/// Everything GitHub holds. Cloned whole for a read that lags.
#[derive(Clone, Default)]
pub(crate) struct World {
    repos: Repos,
    commits: HashMap<String, Commit>,
    /// Every tree a commit has had, by its name: the patches it holds.
    trees: HashMap<String, BTreeSet<String>>,
    /// Commit statuses by commit, newest first, as GitHub lists them.
    statuses: HashMap<String, Vec<Value>>,
    /// Check runs by commit, as GitHub lists them.
    checks: HashMap<String, Vec<Value>>,
    annotations: HashMap<u64, Vec<crate::api::Annotation>>,
    /// Dispatched workflow runs by repo, as `dispatch` starts them.
    workflow_runs: HashMap<RepoKey, Vec<Value>>,
    pushes: HashMap<(RepoKey, String), BTreeMap<String, crate::api::User>>,
    history_limits: HashMap<(String, String), usize>,
    commit_records: HashMap<String, Value>,
    diffs: HashMap<(String, String), String>,
    /// Each check run's job's artifacts, by the job's check run id: name
    /// and GitHub's zip of it.
    artifacts: HashMap<u64, Vec<(String, Vec<u8>)>>,
    /// The jobs, by check run id, whose artifacts GitHub lists as expired.
    expired: BTreeSet<u64>,
    /// The runner each job ran on, when it isn't a fresh one of its own.
    runners: HashMap<u64, String>,
    /// Cancel requests GitHub accepts and does nothing about.
    cancel_ignored: bool,
    /// A workflow's run list shows only this many of the newest runs.
    list_cap: Option<usize>,
    /// The run list cannot be read whole.
    list_incomplete: bool,
    /// Pairs of patches that change the same lines.
    clashes: BTreeSet<(String, String)>,
    /// Patches that change lines every other patch does.
    clashing: BTreeSet<String>,
    /// The files each patch changes, when it isn't [`SOME_FILE`] alone.
    touched: HashMap<String, Vec<Touched>>,
    /// Every merge made, as (repo, branch, head).
    merges: Vec<(RepoKey, String, String)>,
    /// Commits made, as (tree, parent, message), by `make_commit`.
    made: Vec<(String, String, String)>,
    /// PRs whose merge GitHub refuses, and what it says.
    refused: HashMap<(RepoKey, u64), String>,
    /// The last commit sha, check run id and PR number given out.
    shas: u64,
    runs: u64,
    /// Refs outside branches, such as the ledger's anchor, by repo and name.
    refs: HashMap<(RepoKey, String), crate::anchor::Kept>,
    /// Every commit a ref has been moved to.
    ref_commits: HashMap<String, crate::anchor::Kept>,
    /// Each repo's notes refs, by repo and name.
    notes: HashMap<(RepoKey, String), crate::notes::Kept>,
    /// The login each renamed account has now, by its id ([`Hub::rename`]).
    renamed: HashMap<u64, String>,
}

#[derive(Clone, Debug)]
struct Commit {
    parents: Vec<String>,
    patches: BTreeSet<String>,
    /// Made and signed by GitHub, as its merges are.
    by_github: bool,
}

/// A status the train posted, read back.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Posted {
    pub(crate) sha: String,
    pub(crate) mark: Mark,
    pub(crate) description: String,
    pub(crate) url: Option<String>,
}

/// The name of the tree holding `patches`: forty hex digits, as git's are.
pub(crate) fn tree_of<S: AsRef<str>>(patches: &[S]) -> String {
    let set: BTreeSet<&str> = patches.iter().map(AsRef::as_ref).collect();
    let mut h = Sha1::new();
    for p in set {
        h.update(p.as_bytes());
        h.update(b"\n");
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn names(set: &BTreeSet<String>) -> Vec<String> {
    set.iter().cloned().collect()
}

/// Parses one of GitHub's answers as the API client does.
pub(crate) fn parse<T: serde::de::DeserializeOwned>(v: &Value) -> T {
    serde_json::from_value(v.clone()).unwrap_or_else(|e| panic!("{e}: {v}"))
}

impl Hub {
    /// GitHub with `repo` alone, its default branch `main` at `trunk`, a
    /// commit holding nothing; and the signer's repo, its default branch
    /// at the signer commit.
    pub(crate) fn new(repo: &str, trunk: &str) -> Self {
        let hub = Self {
            world: RefCell::default(),
            faults: faults::Faults::default(),
            log: RefCell::default(),
            clock: Cell::new(0),
        };
        hub.add_repo(repo, "main", trunk);
        let signer = testing::signer().repo.to_string();
        hub.add_repo(&signer, "main", "5150000000000000000000000000000000000000");
        hub.set_signer(&[testing::SIGNER_SHA]);
        hub
    }

    /// Another repo, its default branch at `root`, a commit holding nothing.
    pub(crate) fn add_repo(&self, repo: &str, default: &str, root: &str) {
        self.commit_as(root, &[], BTreeSet::new());
        let mut w = self.world.borrow_mut();
        let r = w.repos.entry(repo).or_default();
        r.default = default.into();
        r.branches.insert(default.into(), root.into());
    }

    /// The time now, in GitHub's format, a second later than last asked.
    pub(crate) fn now(&self) -> String {
        let t = self.clock.get() + 1;
        self.clock.set(t);
        format!("2026-10-29T12:{:02}:{:02}Z", t / 60 % 60, t % 60)
    }

    fn next_sha(&self) -> String {
        let mut w = self.world.borrow_mut();
        w.shas += 1;
        format!("{:0>40x}", 0x00c0_ffee_0000_u64 + w.shas)
    }

    // Commits.

    /// Makes commit `sha` on `parents`, holding `patches`; its tree is
    /// named for them.
    fn commit_as(&self, sha: &str, parents: &[String], patches: BTreeSet<String>) {
        let mut w = self.world.borrow_mut();
        w.trees.insert(tree_of(&names(&patches)), patches.clone());
        w.commits.insert(
            sha.into(),
            Commit {
                parents: parents.to_vec(),
                patches,
                by_github: false,
            },
        );
    }

    /// Commit `sha` on `parents`, holding what its first parent does and a
    /// patch of its own: made and signed by GitHub, as its merges are, or
    /// by someone else.
    pub(crate) fn put_commit(&self, sha: &str, parents: &[&str], by_github: bool) {
        let first = parents
            .first()
            .and_then(|p| self.world.borrow().commits.get(*p).cloned());
        let mut patches = first.map(|c| c.patches).unwrap_or_default();
        patches.insert(sha.into());
        let parents: Vec<String> = parents.iter().map(|p| (*p).to_owned()).collect();
        self.commit_as(sha, &parents, patches);
        if by_github {
            self.by_github(sha);
        }
    }

    /// Commit `sha` on `on`, adding the patch `patch` to what it holds.
    pub(crate) fn change(&self, sha: &str, on: &str, patch: &str) -> String {
        let mut patches = self.patches(on);
        patches.insert(patch.into());
        self.commit_as(sha, &[on.into()], patches);
        sha.into()
    }

    /// A new commit on `on` adding `patch`: its sha.
    pub(crate) fn add(&self, on: &str, patch: &str) -> String {
        let sha = self.next_sha();
        self.change(&sha, on, patch)
    }

    /// A new commit on `on` taking the patch `patch` out of what it holds,
    /// as a revert made outside the code under test does: its sha.
    pub(crate) fn take_out(&self, on: &str, patch: &str) -> String {
        let sha = self.next_sha();
        self.take_out_as(&sha, on, patch)
    }

    /// The same, as commit `sha`.
    pub(crate) fn take_out_as(&self, sha: &str, on: &str, patch: &str) -> String {
        let mut patches = self.patches(on);
        patches.remove(patch);
        self.commit_as(sha, &[on.into()], patches);
        sha.into()
    }

    /// Commit `sha` was made and signed by GitHub, as its merges are.
    pub(crate) fn by_github(&self, sha: &str) {
        self.world
            .borrow_mut()
            .commits
            .get_mut(sha)
            .unwrap()
            .by_github = true;
    }

    /// The patches commit `sha` holds.
    pub(crate) fn patches(&self, sha: &str) -> BTreeSet<String> {
        self.world.borrow().commits[sha].patches.clone()
    }

    /// The patches commit `sha` holds, as a list.
    pub(crate) fn holding(&self, sha: &str) -> Vec<String> {
        names(&self.patches(sha))
    }

    /// The tree of commit `sha`.
    pub(crate) fn tree_at(&self, sha: &str) -> String {
        tree_of(&self.holding(sha))
    }

    pub(crate) fn parents(&self, sha: &str) -> Vec<String> {
        self.world.borrow().commits[sha].parents.clone()
    }

    /// Commit `sha`'s first parent.
    pub(crate) fn parent(&self, sha: &str) -> String {
        self.parents(sha)[0].clone()
    }

    /// Whether `commit` is `at` or one of its ancestors.
    pub(crate) fn reaches(&self, at: &str, commit: &str) -> bool {
        self.world.borrow().reaches(at, commit)
    }

    /// Patches `a` and `b` change the same lines.
    pub(crate) fn clash(&self, a: &str, b: &str) {
        let pair = if a < b { (a, b) } else { (b, a) };
        self.world
            .borrow_mut()
            .clashes
            .insert((pair.0.into(), pair.1.into()));
    }

    /// No patch clashes with another any more.
    pub(crate) fn unclash(&self) {
        let mut w = self.world.borrow_mut();
        w.clashes.clear();
        w.clashing.clear();
    }

    /// Patch `a` changes lines every other patch does.
    pub(crate) fn clash_with_all(&self, a: &str) {
        self.world.borrow_mut().clashing.insert(a.into());
    }

    /// Patch `patch` changes `paths`.
    pub(crate) fn touch(&self, patch: &str, paths: &[&str]) {
        let files = paths
            .iter()
            .map(|p| Touched {
                path: (*p).into(),
                from: None,
            })
            .collect();
        self.world.borrow_mut().touched.insert(patch.into(), files);
    }

    /// Commits `make_commit` made, as (tree, parent, message).
    pub(crate) fn made(&self) -> Vec<(String, String, String)> {
        self.world.borrow().made.clone()
    }

    /// The signer's repo's default branch: these commits, oldest first, on
    /// its root.
    pub(crate) fn set_signer(&self, chain: &[&str]) {
        let signer = testing::signer().repo.to_string();
        let mut at = self.world.borrow().repos[signer.as_str()].branches["main"].clone();
        // Back to its root, then the chain on it.
        while let Some(p) = self.parents(&at).first().cloned() {
            at = p;
        }
        for c in chain {
            self.commit_as(c, &[at.clone()], BTreeSet::new());
            at = (*c).into();
        }
        self.set_branch(&signer, "main", &at);
    }

    // The log.

    /// What each call of this kind asked, in order.
    pub(crate) fn asked(&self, call: Call) -> Vec<Vec<String>> {
        self.log
            .borrow()
            .iter()
            .filter(|(c, _)| *c == call)
            .map(|(_, a)| a.clone())
            .collect()
    }

    /// How many calls of this kind were made.
    pub(crate) fn count(&self, call: Call) -> usize {
        self.asked(call).len()
    }

    // The model's own moves, which the traits' impls make.

    /// Merges `head` into branch `into` in `repo`, three-way, as GitHub's
    /// merge API does: `None` when it's merged already, an error when it
    /// conflicts.
    fn merge_into(&self, repo: &str, into: &str, head: &str) -> Result<Option<String>, ()> {
        let at = self.branch_at(repo, into).ok_or(())?;
        if self.reaches(&at, head) {
            return Ok(None);
        }
        let merged = self.world.borrow().three_way(&at, head).ok_or(())?;
        let sha = self.next_sha();
        self.commit_as(&sha, &[at, head.into()], merged);
        self.by_github(&sha);
        self.set_branch(repo, into, &sha);
        self.world
            .borrow_mut()
            .merges
            .push((RepoKey::new(repo), into.into(), head.into()));
        Ok(Some(sha))
    }

    /// Squashes PR `number`'s head `head` onto its base branch, as its
    /// merge does: the new commit, linked to it, and the PR merged and
    /// closed, its branch deleted if it's the repo's own.
    /// Squashes PR `number` at `head` onto its base, as a commit saying
    /// `message`, the way GitHub's merge does.
    fn squash(
        &self,
        repo: &str,
        number: u64,
        head: &str,
        message: &crate::train::Message,
    ) -> Result<String, String> {
        let p = self.pull_json(repo, number);
        let base = p["base"]["ref"].as_str().unwrap().to_owned();
        let tip = self.branch_at(repo, &base).ok_or("no base branch")?;
        let merged = self
            .world
            .borrow()
            .three_way(&tip, head)
            .ok_or("Pull Request is not mergeable")?;
        let sha = self.next_sha();
        self.commit_as(&sha, &[tip], merged);
        self.by_github(&sha);
        let mut record = fixtures::commit();
        record["commit"]["message"] = json!(message.whole());
        self.commit_response(&sha, record);
        self.set_branch(repo, &base, &sha);
        self.link(repo, &sha, &[number]);
        let at = self.now();
        self.edit_pull(repo, number, |p| {
            p["state"] = json!("closed");
            p["merged"] = json!(true);
            p["merged_at"] = json!(at);
            p["merge_commit_sha"] = json!(sha);
        });
        self.happened(repo, number, "merged");
        self.happened(repo, number, "closed");
        let branch = p["head"]["ref"].as_str().unwrap();
        if self.branch_at(repo, branch).as_deref() == Some(head) {
            self.remove_branch(repo, branch);
        }
        Ok(sha)
    }
}

impl World {
    fn reaches(&self, at: &str, commit: &str) -> bool {
        let mut todo = vec![at.to_owned()];
        let mut seen = BTreeSet::new();
        while let Some(c) = todo.pop() {
            if c == commit {
                return true;
            }
            if seen.insert(c.clone()) {
                todo.extend(
                    self.commits
                        .get(&c)
                        .into_iter()
                        .flat_map(|c| c.parents.clone()),
                );
            }
        }
        false
    }

    /// Every ancestor of `at`, itself included, nearest first.
    fn ancestors(&self, at: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut todo = std::collections::VecDeque::from([at.to_owned()]);
        let mut seen = BTreeSet::new();
        while let Some(c) = todo.pop_front() {
            if seen.insert(c.clone()) {
                todo.extend(
                    self.commits
                        .get(&c)
                        .into_iter()
                        .flat_map(|c| c.parents.clone()),
                );
                out.push(c);
            }
        }
        out
    }

    /// `a` and `b`'s merge base, as git picks it: a common ancestor no
    /// other common ancestor descends from. Where there are several, the
    /// least by name, so the answer never hangs on the order of the
    /// arguments or of a merge's parents.
    fn merge_base(&self, a: &str, b: &str) -> Option<String> {
        let of_a: BTreeSet<String> = self.ancestors(a).into_iter().collect();
        let common: BTreeSet<String> = self
            .ancestors(b)
            .into_iter()
            .filter(|c| of_a.contains(c))
            .collect();
        common
            .iter()
            .find(|c| !common.iter().any(|d| d != *c && self.reaches(d, c)))
            .cloned()
    }

    fn clashes(&self, a: &str, b: &str) -> bool {
        let pair = if a < b { (a, b) } else { (b, a) };
        a != b
            && (self.clashing.contains(a)
                || self.clashing.contains(b)
                || self.clashes.contains(&(pair.0.into(), pair.1.into())))
    }

    /// What merging `theirs` into `ours` holds: what either changed since
    /// their merge base, together. `None` when a patch one changed clashes
    /// with another the other changed.
    fn three_way(&self, ours: &str, theirs: &str) -> Option<BTreeSet<String>> {
        let base = self.merge_base(ours, theirs)?;
        let (base, ours, theirs) = (
            &self.commits[&base].patches,
            &self.commits[ours].patches,
            &self.commits[theirs].patches,
        );
        let ours_changed: Vec<&String> = base.symmetric_difference(ours).collect();
        let theirs_changed: Vec<&String> = base.symmetric_difference(theirs).collect();
        for p in &ours_changed {
            if theirs_changed.iter().any(|q| self.clashes(p, q)) {
                return None;
            }
        }
        Some(
            ours.union(theirs)
                .filter(|x| (ours.contains(*x) && theirs.contains(*x)) || !base.contains(*x))
                .cloned()
                .collect(),
        )
    }

    /// The files comparing `base...head` lists: what each patch changes
    /// that `head` added or took out since their merge base.
    fn compare(&self, base: &str, head: &str) -> Option<Vec<Touched>> {
        let fork = self.merge_base(base, head)?;
        let had = &self.commits[&fork].patches;
        let mut files: Vec<Touched> = Vec::new();
        for p in self.commits[head].patches.symmetric_difference(had) {
            let touched = self.touched.get(p).cloned().unwrap_or_else(|| {
                vec![Touched {
                    path: SOME_FILE.into(),
                    from: None,
                }]
            });
            for t in touched {
                if !files.iter().any(|f| f.path == t.path) {
                    files.push(t);
                }
            }
        }
        Some(files)
    }
}

/// Runs `writers` on a thread of their own and fails when it doesn't finish
/// within `secs`: a writer waiting on another's ledger lock in the same
/// process never would, so a test of writers that mustn't wait fails there
/// rather than hangs.
pub(crate) fn unblocked(secs: u64, writers: impl FnOnce() + Send + 'static) {
    use std::sync::mpsc::{RecvTimeoutError, channel};
    let (done, finished) = channel();
    let thread = std::thread::spawn(move || {
        writers();
        let _ = done.send(());
    });
    match finished.recv_timeout(std::time::Duration::from_secs(secs)) {
        Ok(()) => thread.join().unwrap(),
        Err(RecvTimeoutError::Timeout) => {
            panic!("a writer still waits on the ledger's lock after {secs}s")
        }
        Err(RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(thread.join().unwrap_err())
        }
    }
}

/// One of GitHub's recorded answers with `over`'s fields written over it.
fn built(mut recorded: Value, over: &Value) -> Value {
    merge_json(&mut recorded, over);
    recorded
}

/// Writes `over`'s fields over `v`'s, objects field by field.
fn merge_json(v: &mut Value, over: &Value) {
    match (v, over) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, x) in b {
                match a.get_mut(k) {
                    Some(y) if y.is_object() && x.is_object() => merge_json(y, x),
                    _ => _ = a.insert(k.clone(), x.clone()),
                }
            }
        }
        (v, over) => *v = over.clone(),
    }
}

mod tests;
