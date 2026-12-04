//! The few GitHub REST reads ingest needs, behind [`Source`] so tests can
//! feed it recorded answers. REST only: it's billed per call, not by the
//! shape of the query, and every automation on the box shares the quota.

use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use ureq::tls::{RootCerts, TlsConfig};

use conary_core::policy::{Paths, Touched, raises};

use crate::cache::{Cache, Etags};
use crate::tokens::Tokens;

/// An account as GitHub names one: its login, a label a rename changes, and
/// its numeric id, which says whose it is ([`crate::account`]).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct User {
    pub login: String,
    pub id: u64,
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Ref {
    pub sha: String,
    #[serde(rename = "ref")]
    pub name: String,
    /// The repository the branch is in; null for a deleted fork's head.
    pub repo: Option<RefRepo>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RefRepo {
    /// `owner/name`.
    pub full_name: Option<String>,
    pub default_branch: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    pub state: String,
    pub title: String,
    pub body: Option<String>,
    pub user: User,
    pub merged: Option<bool>,
    pub created_at: Option<String>,
    /// When anything about the PR itself last changed: a push, a retarget,
    /// a close or reopen, an edit, a comment. To the second.
    pub updated_at: Option<String>,
    pub merged_at: Option<String>,
    pub merge_commit_sha: Option<String>,
    pub auto_merge: Option<serde_json::Value>,
    pub base: Ref,
    pub head: Ref,
    #[serde(default)]
    pub labels: Vec<Label>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Label {
    pub name: String,
}

impl PullRequest {
    /// The labels among its own that raise its class ([`raises`]).
    pub fn raises(&self) -> Vec<String> {
        raises(self.labels.iter().map(|l| l.name.as_str()))
    }

    /// The list endpoint leaves out `merged`; `merged_at` is on both.
    pub fn is_merged(&self) -> bool {
        self.merged.unwrap_or(false) || self.merged_at.is_some()
    }

    /// Whether the PR is against its repository's trunk, the default branch.
    pub fn targets_trunk(&self) -> bool {
        self.base
            .repo
            .as_ref()
            .is_some_and(|r| r.default_branch == self.base.name)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct CheckRun {
    /// GitHub's id for the run. A rerun is a new run, with a higher id.
    pub id: u64,
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub html_url: Option<String>,
    pub started_at: Option<String>,
    /// The suite it ran in: one workflow run's, under GitHub Actions. A
    /// rerun is in the suite of the run it reruns.
    pub check_suite: Option<CheckSuite>,
    /// What it reports: a service producer's signed statement rides in its
    /// text (`docs/ci-attestation.md`, service producer attestations).
    #[serde(default)]
    pub output: Option<CheckOutput>,
    /// The App that made it, as GitHub's REST answer names it: none when
    /// the answer didn't say.
    #[serde(default)]
    pub app: Option<CheckApp>,
}

impl CheckRun {
    /// Whether GitHub Actions made it: a job, which only CI's attestation
    /// can prove.
    pub fn by_actions(&self) -> bool {
        self.app
            .as_ref()
            .is_some_and(|a| a.slug == "github-actions")
    }
}

/// The App that made a check run.
#[derive(Debug, Clone, Deserialize)]
pub struct CheckApp {
    pub slug: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CheckOutput {
    #[serde(default)]
    pub text: Option<String>,
}

/// One run of a workflow, as the workflow's run list shows it.
#[derive(Debug, Clone, Deserialize)]
pub struct WorkflowRun {
    pub id: u64,
    /// The workflow's `run-name`. A dispatched run's carries its dispatch id.
    #[serde(default)]
    pub display_title: Option<String>,
    pub status: String,
    #[serde(default)]
    pub conclusion: Option<String>,
    /// The commit the run is on: a dispatch's is its ref's tip, never the
    /// PR's head, and its jobs' check runs are on that commit.
    #[serde(default)]
    pub head_sha: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CheckSuite {
    pub id: u64,
}

#[derive(Debug, Deserialize)]
struct CheckRuns {
    total_count: usize,
    check_runs: Vec<CheckRun>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Status {
    pub context: String,
    pub state: String,
    pub description: Option<String>,
    pub target_url: Option<String>,
    pub created_at: Option<String>,
    /// Who posted it: anyone who can push can post any context.
    pub creator: Option<User>,
}

/// The `state` of `statuses`'s newest entry for `context` when written by one
/// of `authors`; `None` if `context` is absent or its newest entry is by
/// another account.
pub(crate) fn own_status_state(
    statuses: &[Status],
    context: &str,
    authors: &crate::account::Accounts,
) -> Option<String> {
    statuses
        .iter()
        .find(|s| s.context == context)
        .filter(|s| authors.has(s.creator.as_ref()))
        .map(|s| s.state.clone())
}

/// Whether `statuses` (newest first, as GitHub lists them) already has `state`
/// as the newest status of `context` written by one of `authors`.
///
/// Checking the newest status of `context` first ensures a status written by
/// another account never counts as the flow's own, and a newer status from
/// another account does not hide behind an older one from the flow.
pub(crate) fn status_state_matches(
    statuses: &[Status],
    context: &str,
    state: &str,
    authors: &crate::account::Accounts,
) -> bool {
    own_status_state(statuses, context, authors).as_deref() == Some(state)
}

#[derive(Debug, Clone, Deserialize)]
pub struct Review {
    pub id: Option<u64>,
    pub state: Option<String>,
    pub user: Option<User>,
    pub body: Option<String>,
    pub commit_id: Option<String>,
    pub html_url: Option<String>,
    pub submitted_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Comment {
    pub user: Option<User>,
    pub body: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub html_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Parent {
    pub sha: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Commit {
    pub sha: String,
    pub parents: Vec<Parent>,
    /// The GitHub account the committer's email belongs to.
    pub committer: Option<Login>,
    pub commit: Option<CommitDetail>,
}

impl Commit {
    /// Whether GitHub itself made this commit, merging a PR from the web or
    /// the API: committed as its `web-flow` account, by id, and signed with
    /// GitHub's key. A merge made locally and pushed can't be.
    pub fn made_by_github(&self) -> bool {
        /// GitHub's `web-flow` account's id.
        const WEB_FLOW: u64 = 19_864_447;
        self.committer.as_ref().is_some_and(|c| c.id == WEB_FLOW)
            && self
                .commit
                .as_ref()
                .and_then(|c| c.verification.as_ref())
                .is_some_and(|v| v.verified)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Login {
    pub login: String,
    pub id: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CommitDetail {
    pub message: Option<String>,
    pub author: Option<Identity>,
    pub committer: Option<Identity>,
    pub verification: Option<Verification>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Identity {
    pub email: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Verification {
    pub verified: bool,
}

#[derive(Debug, Deserialize)]
struct PullNumber {
    number: u64,
}

/// Something that happened to a PR, from its timeline: retargeted, closed or
/// reopened among the rest.
#[derive(Debug, Clone, Deserialize)]
pub struct Event {
    pub event: Option<String>,
    pub created_at: Option<String>,
    /// Who did it: a `User` or a `Bot`, or `None` for a deleted account.
    pub actor: Option<User>,
    /// The label a `labeled` or `unlabeled` event is about.
    pub label: Option<Label>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Comparison {
    merge_base_commit: Parent,
    #[serde(default)]
    pub(crate) files: Vec<ComparedFile>,
}

/// One file a comparison changes, and where it started if it was renamed
/// or copied.
#[derive(Debug, Deserialize)]
pub(crate) struct ComparedFile {
    filename: String,
    previous_filename: Option<String>,
}

/// The most files GitHub lists for a comparison. It says nothing of the
/// rest, so a list this long may be cut short.
pub const COMPARED_FILES: usize = 300;

/// One note GitHub made on a check run: its level (`notice`, `warning` or
/// `failure`) and its words.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Annotation {
    #[serde(rename = "annotation_level", default)]
    pub level: String,
    pub message: String,
}

/// Whether a check run's annotations say GitHub stopped it at its timeout,
/// which it concludes as cancelled.
pub(crate) fn overran(annotations: &[Annotation]) -> bool {
    annotations.iter().any(|a| {
        a.message
            .contains("has exceeded the maximum execution time")
    })
}

/// Whether one failure annotation is GitHub's, saying the job's runner went
/// away rather than a step failing (burrow-upkeep's `runner_gone`, burrow#1486):
/// shut down under it, its process got SIGTERM and the step wrote no verdict
/// of its own (exit 143); or GitHub lost the runner altogether.
fn runner_gone(message: &str) -> bool {
    message == "Process completed with exit code 143."
        || message.starts_with("The hosted runner lost communication with the server.")
}

/// Whether a failed check run's annotations say only that its runner went
/// away: at least one failure annotation, every one of them GitHub's
/// runner-gone words, and none of the step's own.
pub(crate) fn runner_lost(annotations: &[Annotation]) -> bool {
    let mut failures = annotations
        .iter()
        .filter(|a| a.level == "failure")
        .peekable();
    failures.peek().is_some() && failures.all(|a| runner_gone(&a.message))
}

pub use error::{ApiCause, ApiError, unavailable};
pub use limit::{MAX_WAIT, UNSAID_WAIT, limit};
#[cfg(test)]
pub(crate) use limit::{Stop, holding};

/// Which of a repo's PRs to list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pulls {
    /// Every one, all states, oldest first.
    All,
    /// The open ones.
    Open,
    /// The hundred closed most recently updated, newest first.
    RecentlyClosed,
}

/// Where ingest reads GitHub from.
pub trait Source {
    fn diff(&self, repo: &str, base: &str, head: &str) -> Result<String, ApiError>;
    fn comments(&self, repo: &str, pr: u64) -> Result<Vec<Comment>, ApiError>;
    fn compare_commits(&self, repo: &str, base: &str, head: &str) -> Result<History, ApiError>;
    fn pull(&self, repo: &str, number: u64) -> Result<PullRequest, ApiError>;
    fn pulls(&self, repo: &str, which: Pulls) -> Result<Vec<PullRequest>, ApiError>;
    fn check_runs(&self, repo: &str, sha: &str) -> Result<Vec<CheckRun>, ApiError>;
    /// What GitHub noted on check run `run`.
    fn annotations(&self, repo: &str, run: u64) -> Result<Vec<Annotation>, ApiError>;
    fn statuses(&self, repo: &str, sha: &str) -> Result<Vec<Status>, ApiError>;
    fn reviews(&self, repo: &str, number: u64) -> Result<Vec<Review>, ApiError>;
    fn commit(&self, repo: &str, sha: &str) -> Result<Commit, ApiError>;
    /// The PRs GitHub links a commit to: the one whose merge, squash or
    /// rebase made it, for a commit on trunk.
    fn commit_pulls(&self, repo: &str, sha: &str) -> Result<Vec<u64>, ApiError>;
    /// What happened to the PR, oldest first.
    fn timeline(&self, repo: &str, number: u64) -> Result<Vec<Event>, ApiError>;
    /// The best common ancestor of two commits.
    fn merge_base(&self, repo: &str, a: &str, b: &str) -> Result<String, ApiError>;
    /// The files `head` changes from `base`, an ancestor of it, renames and
    /// copies with where they started.
    fn files(&self, repo: &str, base: &str, head: &str) -> Result<Paths, ApiError>;
}

/// The REST API, with its tokens, and the writer's [`Etags`] if it keeps them.
pub struct Api {
    agent: ureq::Agent,
    base: String,
    tokens: Tokens,
    etags: Option<Etags>,
    event_queue: Option<std::sync::Arc<crate::events::Queue>>,
    /// For an API serving one pass, the first rate limit it met, which every
    /// call after it fails with unasked.
    stop: Option<limit::Stop>,
    /// The longest one call may take, and one paged read, all its pages.
    call_for: Duration,
    read_for: Duration,
}

/// The longest one call may take, its answer read whole. GitHub answers in
/// seconds and gives up on a request itself after ten, so a call this long
/// has stalled on a connection gone quiet. Waited on, it would hold what
/// made it (a train's step, the ledger's lock) until its unit's own limit;
/// cut off, it's GitHub unavailable, and asked again later.
const CALL_FOR: Duration = Duration::from_secs(60);

/// The longest one paged read may take, all its pages: one of thousands of
/// pages goes on reading, and one whose pages keep coming slowly is cut off
/// as GitHub unavailable, its pass booked again, rather than holding the
/// pass. Each page's call is cut off at what's left of it.
pub(crate) const READ_FOR: Duration = Duration::from_secs(5 * 60);

impl Api {
    /// `base` is the API root, `https://api.github.com` on github.com.
    pub fn new(base: &str, tokens: Tokens) -> Self {
        Self::through(base, tokens, ureq::Proxy::try_from_env(), CALL_FOR)
    }

    /// Through `proxy`, or straight to GitHub when `None`, each call cut
    /// off at `call_for`.
    pub(crate) fn through(
        base: &str,
        tokens: Tokens,
        proxy: Option<ureq::Proxy>,
        call_for: Duration,
    ) -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(call_for))
            .proxy(proxy)
            .tls_config(
                TlsConfig::builder()
                    .root_certs(RootCerts::PlatformVerifier)
                    .build(),
            )
            .user_agent("conary")
            // Every status is read here: a 304 is an answer, and which
            // errors are GitHub's limits is told from their headers.
            .http_status_as_error(false)
            .build();
        Self {
            agent: ureq::Agent::new_with_config(config),
            base: base.trim_end_matches('/').to_owned(),
            tokens,
            etags: None,
            event_queue: None,
            stop: None,
            call_for,
            read_for: READ_FOR,
        }
    }

    /// Record exact status response IDs so ingress can distinguish echoes
    /// from external writes, without suppressing permission revocations.
    pub fn with_event_queue(mut self, queue: std::sync::Arc<crate::events::Queue>) -> Self {
        self.event_queue = Some(queue);
        self
    }

    /// Reads ask GitHub whether what's kept in `etags` is still current, and
    /// an answer that it is costs none of the rate limit.
    pub fn with_etags(mut self, etags: Etags) -> Self {
        self.etags = Some(etags);
        self
    }

    /// [`Self::with_etags`], or every read asked in full with no store
    /// ([`crate::cache::kept`]).
    pub fn with_store(self, etags: Option<Etags>) -> Self {
        match etags {
            Some(etags) => self.with_etags(etags),
            None => self,
        }
    }

    /// The cache its answers are kept in, if any: its reader's merge bases
    /// are kept there too.
    pub fn cache(&self) -> Option<&Cache> {
        self.etags.as_ref().map(Etags::cache)
    }

    /// For an API serving one pass: once a call meets GitHub's rate limit,
    /// every call after it fails with that limit unasked, so the pass asks
    /// nothing more of a GitHub that asked to be left alone, and stops.
    pub fn stopping_at_limits(mut self) -> Self {
        self.stop = Some(limit::Stop::default());
        self
    }

    /// The rate limit this API met, when it stops at limits and met one.
    pub fn limited(&self) -> Option<ApiError> {
        self.stop.as_ref()?.met()
    }

    /// The token for `repo`, unless this API stopped at a limit: every call
    /// with a token asks for it first.
    fn token(&self, repo: &str) -> Result<String, ApiError> {
        match self.limited() {
            Some(limit) => Err(limit),
            None => self.tokens.of(repo),
        }
    }

    /// The Authorization header for `path`: its repository's token.
    fn authorization(&self, path: &str) -> Result<String, ApiError> {
        let repo = repo_of(path)
            .ok_or_else(|| ApiError::new(format!("{}{path}: not a repository's", self.base)))?;
        Ok(format!("Bearer {}", self.token(repo)?))
    }

    /// An error status, as [`status_error`] names it, kept as the limit this
    /// API stops at when it's one.
    fn failed(&self, url: &str, response: &mut Response) -> ApiError {
        self.met(status_error(url, response))
    }

    /// `error`, kept as the limit this API stops at when it's the first.
    fn met(&self, error: ApiError) -> ApiError {
        if let Some(stop) = &self.stop {
            stop.meet(&error);
        }
        error
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        self.get_within(path, self.call_for)
    }

    /// A page of a paged read, its call cut off at what's `left` of the
    /// read.
    fn get_within<T: DeserializeOwned>(&self, path: &str, left: Duration) -> Result<T, ApiError> {
        self.get_found_within(path, left)?.ok_or_else(|| {
            ApiError::new(format!("{}{path}: not found", self.base))
                .with_cause(ApiCause::HttpStatus(404))
        })
    }

    /// `None` for a 404.
    fn get_found<T: DeserializeOwned>(&self, path: &str) -> Result<Option<T>, ApiError> {
        self.get_found_within(path, self.call_for)
    }

    /// The cut-off of a call with `left` of its read: whichever is sooner.
    fn cut(&self, left: Duration) -> Option<Duration> {
        Some(left.min(self.call_for))
    }

    /// A write: `POST`, or `PATCH` when `patch`, with a JSON body.
    fn send<T: DeserializeOwned>(
        &self,
        patch: bool,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<T, ApiError> {
        let url = format!("{}{path}", self.base);
        let request = if patch {
            self.agent.patch(&url)
        } else {
            self.agent.post(&url)
        };
        let mut response = request
            .header("Authorization", &self.authorization(path)?)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send_json(body)
            .map_err(|e| unreachable(&url, e))?;
        if !response.status().is_success() {
            return Err(self.failed(&url, &mut response));
        }
        let bytes = read(&url, &mut response)?;
        if path.split('/').nth(4) == Some("statuses")
            && let Some(queue) = &self.event_queue
        {
            let status: serde_json::Value = parse(&url, &bytes)?;
            let id = status["id"]
                .as_u64()
                .ok_or_else(|| ApiError::new("status response lacks ID"))?;
            queue
                .own_status(
                    repo_of(path).expect("authorized repository path"),
                    id,
                    crate::flow::jobs::now(),
                )
                .map_err(|_| ApiError::new("could not record owned status ID"))?;
        }
        parse(&url, &bytes)
    }

    fn pages<T: DeserializeOwned>(&self, path: &str) -> Result<Vec<T>, ApiError> {
        let sep = if path.contains('?') { '&' } else { '?' };
        paged(path, self.read_for, |page, left| {
            let items: Vec<T> =
                self.get_within(&format!("{path}{sep}per_page=100&page={page}"), left)?;
            // A short page is the last.
            let more = items.len() == PER_PAGE;
            Ok(Page { items, more })
        })
    }
}

/// The most GitHub answers in one page.
pub(crate) const PER_PAGE: usize = 100;

/// One page of a paged read: what it held, and whether GitHub has more.
pub(crate) struct Page<T> {
    pub(crate) items: Vec<T>,
    pub(crate) more: bool,
}

/// Reads `what` page by page to the end of its data, asking `page` for each
/// from the first with what's left of `within`, the read's deadline. Past
/// it, the read fails as GitHub unavailable, as a call cut off does.
pub(crate) fn paged<T>(
    what: &str,
    within: Duration,
    mut page: impl FnMut(usize, Duration) -> Result<Page<T>, ApiError>,
) -> Result<Vec<T>, ApiError> {
    let start = std::time::Instant::now();
    let mut all = Vec::new();
    for n in 1.. {
        let left = within.saturating_sub(start.elapsed());
        if left.is_zero() {
            return Err(ApiError::unavailable(
                ApiCause::PagedTimeout {
                    within_secs: u32::try_from(within.as_secs()).unwrap_or(u32::MAX),
                    pages: u32::try_from(n - 1).unwrap_or(u32::MAX),
                },
                format!(
                    "{what}: not read in full within {}s, {} pages in",
                    within.as_secs(),
                    n - 1
                ),
            ));
        }
        let got = page(n, left)?;
        all.extend(got.items);
        if !got.more {
            break;
        }
    }
    Ok(all)
}

/// The repository (OWNER/NAME) a path is under, `/repos/OWNER/NAME/...`:
/// every path asked here is.
fn repo_of(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/repos/")?;
    let owner = rest.find('/')?;
    let end = rest[owner + 1..]
        .find(['/', '?'])
        .map_or(rest.len(), |i| owner + 1 + i);
    (owner > 0 && end > owner + 1).then(|| &rest[..end])
}

type Response = ureq::http::Response<ureq::Body>;

/// A request that got no answer. Only what asking again can fix is GitHub
/// unavailable: the network, DNS, a timeout, a connection dropped or stalled,
/// a proxy that didn't answer or is itself unavailable. A bad URL or header, a
/// proxy that refuses (its credentials, its policy), a TLS setup or an answer
/// past the size limit stays as wrong the next time. The error names the URL,
/// never the token.
pub(crate) fn unreachable(url: &str, e: ureq::Error) -> ApiError {
    let (passing, cause) = match &e {
        ureq::Error::Io(io) => (true, ApiCause::Io(io.kind())),
        ureq::Error::Timeout(_) => (true, ApiCause::Timeout),
        ureq::Error::HostNotFound => (true, ApiCause::HostNotFound),
        ureq::Error::ConnectionFailed => (true, ApiCause::ConnectionFailed),
        ureq::Error::BodyStalled => (true, ApiCause::BodyStalled),
        ureq::Error::ConnectProxyFailed(reason) => {
            let status = proxy_status(reason);
            (status.is_none_or(passing_status), ApiCause::Proxy(status))
        }
        _ => (false, ApiCause::Transport),
    };
    let what = format!("{url}: {e}");
    if passing {
        ApiError::unavailable(cause, what)
    } else {
        ApiError::new(what).with_cause(cause)
    }
}

/// The status a proxy refused a tunnel with, `None` when it gave none.
/// ureq carries it only in its reason, "proxy server responded 407/...".
fn proxy_status(reason: &str) -> Option<u16> {
    reason
        .strip_prefix("proxy server responded ")?
        .split('/')
        .next()?
        .parse()
        .ok()
}

/// Whether an error status, GitHub's or a proxy's, is a server too busy or in
/// trouble to answer just now, rather than the request refused.
pub(crate) fn passing_status(status: u16) -> bool {
    status == 429 || status >= 500
}

pub(crate) fn read(url: &str, response: &mut Response) -> Result<Vec<u8>, ApiError> {
    response
        .body_mut()
        .read_to_vec()
        .map_err(|e| unreachable(url, e))
}

fn parse<T: DeserializeOwned>(url: &str, body: &[u8]) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|e| {
        ApiError::new(format!("{url}: {e}")).with_cause(ApiCause::InvalidJson(e.classify()))
    })
}

fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response.headers().get(name).and_then(|v| v.to_str().ok())
}

fn etag(response: &Response) -> Option<&str> {
    header(response, "etag")
}

/// An error status, named with what GitHub said of it. GitHub's limits, a
/// 429 and its own 5xx are passing: GitHub is unavailable, not the request
/// wrong. A limit is a 403 or 429 whose headers say so (the primary one
/// spent, a secondary one's Retry-After) or whose message does: a secondary
/// limit can come with neither header, and a 403's message lost to the
/// network leaves it unknown, so unavailable too. Anything else refused, a
/// permission or validation failure, stays refused. A limit carries the wait
/// GitHub asked for, or a minute when it named none ([`limit::holding`]).
fn status_error(url: &str, response: &mut Response) -> ApiError {
    let status = response.status().as_u16();
    let remaining_zero = header(response, "x-ratelimit-remaining") == Some("0");
    let retry_after = header(response, "retry-after").is_some();
    let wait = waited(response);
    let said = said(url, response);
    let mut what = format!("{url}: http status: {status}");
    let mut words = None;
    match &said {
        Ok(Some(s)) => {
            let errors = s
                .errors
                .as_ref()
                .map(|e| format!(" {e}"))
                .unwrap_or_default();
            let given = format!("{}{errors}", s.message);
            what = format!("{what}: {}", brief(&given));
            words = Some(given);
        }
        Ok(None) => {}
        Err(e) => what = format!("{what}, its message unread: {e}"),
    }
    // GitHub's message names which limit: "You have exceeded a secondary
    // rate limit", or "API rate limit exceeded" for the primary one.
    let message = match &said {
        Ok(Some(s)) => s.message.to_lowercase(),
        _ => String::new(),
    };
    let cause = if status == 429 {
        if remaining_zero {
            ApiCause::PrimaryRateLimit(status)
        } else {
            ApiCause::SecondaryRateLimit(status)
        }
    } else if status == 403 {
        if remaining_zero {
            ApiCause::PrimaryRateLimit(status)
        } else if retry_after || message.contains("secondary rate limit") {
            ApiCause::SecondaryRateLimit(status)
        } else if message.contains("rate limit") {
            ApiCause::PrimaryRateLimit(status)
        } else if matches!(&said, Err(e) if e.unavailable) {
            ApiCause::Http403UnreadableBody
        } else {
            ApiCause::HttpStatus(status)
        }
    } else {
        ApiCause::HttpStatus(status)
    };
    let unavailable = passing_status(status)
        || matches!(
            cause,
            ApiCause::PrimaryRateLimit(_)
                | ApiCause::SecondaryRateLimit(_)
                | ApiCause::Http403UnreadableBody
        );
    let error = if unavailable {
        ApiError::unavailable(cause, what)
    } else {
        ApiError::new(what).with_cause(cause)
    };
    let error = if error.limited() {
        limit::holding(error, wait)
    } else {
        error
    };
    match words {
        Some(words) => error.saying(words),
        None => error,
    }
}

/// The wait a response's headers ask for, from now ([`limit::asked`]).
fn waited(response: &Response) -> Option<u64> {
    limit::asked(
        header(response, "retry-after"),
        header(response, "x-ratelimit-remaining"),
        header(response, "x-ratelimit-reset"),
        crate::flow::jobs::now(),
    )
}

/// What GitHub said of an error status: its message ("API rate limit
/// exceeded", "BadObjectState") and, for a validation failure, the errors it
/// lists. An answer that isn't such JSON isn't GitHub's and says nothing; one
/// that can't be read is an error.
#[derive(Deserialize)]
struct Said {
    message: String,
    errors: Option<serde_json::Value>,
}

fn said(url: &str, response: &mut Response) -> Result<Option<Said>, ApiError> {
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_MESSAGE)
        .read_to_vec()
        .map_err(|e| unreachable(url, e))?;
    Ok(serde_json::from_slice(&body).ok())
}

/// What GitHub said, on one line and no longer than [`MAX_SAID`] characters:
/// enough to tell its causes apart, never a page of it in each log line.
fn brief(said: &str) -> String {
    let line = said.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(MAX_SAID) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line,
    }
}

/// The most characters of what GitHub said an error keeps.
const MAX_SAID: usize = 300;

/// The most of an error answer read for its message.
const MAX_MESSAGE: u64 = 64 * 1024;

impl Source for Api {
    fn diff(&self, repo: &str, base: &str, head: &str) -> Result<String, ApiError> {
        let path = format!("/repos/{repo}/compare/{base}...{head}");
        let url = format!("{}{path}", self.base);
        let mut response = self
            .agent
            .get(&url)
            .header("Authorization", &self.authorization(&path)?)
            .header("Accept", "application/vnd.github.diff")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .call()
            .map_err(|e| unreachable(&url, e))?;
        if !response.status().is_success() {
            return Err(self.failed(&url, &mut response));
        }
        String::from_utf8(read(&url, &mut response)?)
            .map_err(|_| ApiError::new("GitHub diff is not UTF-8"))
    }
    fn comments(&self, repo: &str, pr: u64) -> Result<Vec<Comment>, ApiError> {
        self.pages(&format!("/repos/{repo}/issues/{pr}/comments"))
    }
    fn compare_commits(&self, repo: &str, base: &str, head: &str) -> Result<History, ApiError> {
        self.history(repo, base, head)
    }
    fn pull(&self, repo: &str, number: u64) -> Result<PullRequest, ApiError> {
        self.get(&format!("/repos/{repo}/pulls/{number}"))
    }

    fn pulls(&self, repo: &str, which: Pulls) -> Result<Vec<PullRequest>, ApiError> {
        match which {
            Pulls::All => self.pages(&format!(
                "/repos/{repo}/pulls?state=all&sort=created&direction=asc"
            )),
            Pulls::Open => self.pages(&format!("/repos/{repo}/pulls?state=open")),
            Pulls::RecentlyClosed => self.get(&format!(
                "/repos/{repo}/pulls?state=closed&sort=updated&direction=desc&per_page=100"
            )),
        }
    }

    fn check_runs(&self, repo: &str, sha: &str) -> Result<Vec<CheckRun>, ApiError> {
        // Every run, reruns included, not only each check's latest; the runs
        // come wrapped with their count rather than as a bare page.
        let path = format!("/repos/{repo}/commits/{sha}/check-runs?filter=all");
        let mut read = 0;
        paged(&path, self.read_for, |page, left| {
            let got: CheckRuns =
                self.get_within(&format!("{path}&per_page=100&page={page}"), left)?;
            read += got.check_runs.len();
            let more = got.check_runs.len() == PER_PAGE && read < got.total_count;
            Ok(Page {
                items: got.check_runs,
                more,
            })
        })
    }

    fn annotations(&self, repo: &str, run: u64) -> Result<Vec<Annotation>, ApiError> {
        self.pages(&format!("/repos/{repo}/check-runs/{run}/annotations"))
    }

    fn statuses(&self, repo: &str, sha: &str) -> Result<Vec<Status>, ApiError> {
        self.pages(&format!("/repos/{repo}/commits/{sha}/statuses"))
    }

    fn reviews(&self, repo: &str, number: u64) -> Result<Vec<Review>, ApiError> {
        self.pages(&format!("/repos/{repo}/pulls/{number}/reviews"))
    }

    fn commit(&self, repo: &str, sha: &str) -> Result<Commit, ApiError> {
        self.get(&format!("/repos/{repo}/commits/{sha}"))
    }

    fn commit_pulls(&self, repo: &str, sha: &str) -> Result<Vec<u64>, ApiError> {
        let pulls: Vec<PullNumber> = self.pages(&format!("/repos/{repo}/commits/{sha}/pulls"))?;
        Ok(pulls.into_iter().map(|p| p.number).collect())
    }

    fn timeline(&self, repo: &str, number: u64) -> Result<Vec<Event>, ApiError> {
        self.pages(&format!("/repos/{repo}/issues/{number}/timeline"))
    }

    fn merge_base(&self, repo: &str, a: &str, b: &str) -> Result<String, ApiError> {
        // One page of files is all a comparison costs; only its base is read.
        let c: Comparison = self.get(&format!("/repos/{repo}/compare/{a}...{b}?per_page=1"))?;
        Ok(c.merge_base_commit.sha)
    }

    fn files(&self, repo: &str, base: &str, head: &str) -> Result<Paths, ApiError> {
        // Page one of a comparison lists its files, all of them up to
        // GitHub's cap, whatever the page size of its commits.
        let c: Comparison =
            self.get(&format!("/repos/{repo}/compare/{base}...{head}?per_page=1"))?;
        Ok(compared(c.files))
    }
}

pub(crate) fn compared(files: Vec<ComparedFile>) -> Paths {
    Paths {
        cut: files.len() >= COMPARED_FILES,
        files: files
            .into_iter()
            .map(|f| Touched {
                path: f.filename,
                from: f.previous_filename,
            })
            .collect(),
    }
}

/// RFC 3986 percent-encoding for a path segment or query value.
pub(super) fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

mod actions;
mod conditional;
mod error;
mod flow;
#[cfg(test)]
pub(crate) use flow::ThreadNode;
mod flow_write;
mod history;
pub use history::History;
mod limit;
mod writes;

#[cfg(test)]
mod tests;
