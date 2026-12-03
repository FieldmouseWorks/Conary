//! The extra read-only GitHub projection the flow needs. REST supplies the
//! complete reviews/checks/commits; GraphQL supplies thread resolution and
//! mergeability, which REST does not expose with the same semantics.
use super::*;
use crate::flow::{
    BaseObservation, Ci, Read, ReviewThread, Revision, Snapshot, Suite, ThreadComment, Workflow,
};
use serde::Deserialize;
use std::collections::BTreeMap;

const QUERY: &str = r#"query($owner:String!,$name:String!,$number:Int!) {
 repository(owner:$owner,name:$name) { defaultBranchRef { name target { ... on Commit { oid statusCheckRollup { state } } } } pullRequest(number:$number) {
  headRefOid baseRefName title body isDraft mergeStateStatus updatedAt lastEditedAt additions deletions
  labels(first:100) { pageInfo { hasNextPage } }
  reviewThreads(first:100) { pageInfo { hasNextPage } nodes { id isResolved path line originalLine comments(first:100) { pageInfo { hasNextPage } nodes { author { __typename login ... on User { databaseId } ... on Bot { databaseId } ... on Mannequin { databaseId } ... on Organization { databaseId } } body pullRequestReview { databaseId } } } } }
  reviews { totalCount } comments { totalCount }
  timelineItems(last:50,itemTypes:[UNLABELED_EVENT,RENAMED_TITLE_EVENT]) { pageInfo { hasPreviousPage } nodes { ... on UnlabeledEvent { createdAt label { name } } ... on RenamedTitleEvent { createdAt previousTitle } } }
  retargets: timelineItems(last:1,itemTypes:[BASE_REF_CHANGED_EVENT]) { nodes { ... on BaseRefChangedEvent { createdAt } } }
  renames: timelineItems(last:1,itemTypes:[RENAMED_TITLE_EVENT]) { nodes { ... on RenamedTitleEvent { createdAt } } }
  commits(last:1) { nodes { commit { oid checkSuites(first:100) { ...Suites } } } }
 } }
}
fragment Suites on CheckSuiteConnection { pageInfo { hasNextPage endCursor } nodes {
 databaseId createdAt status conclusion app { slug }
 workflowRun { databaseId file { path } workflow { id name } }
} }"#;

/// The head's check suites after the page that ended at `$after`, read on
/// the head the first page was of, so a push between pages can't mix two.
const SUITES: &str = r#"query($owner:String!,$name:String!,$head:GitObjectID!,$after:String!) {
 repository(owner:$owner,name:$name) { object(oid:$head) { ... on Commit {
  checkSuites(first:100,after:$after) { ...Suites }
 } } }
}
fragment Suites on CheckSuiteConnection { pageInfo { hasNextPage endCursor } nodes {
 databaseId createdAt status conclusion app { slug }
 workflowRun { databaseId file { path } workflow { id name } }
} }"#;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Timeline {
    page_info: Previous,
    nodes: Vec<Event>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Previous {
    has_previous_page: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Event {
    created_at: String,
    label: Option<Label>,
    previous_title: Option<String>,
}
#[derive(Deserialize)]
struct DefaultBranch {
    name: String,
    target: Option<BaseTip>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BaseTip {
    oid: String,
    status_check_rollup: Option<Rollup>,
}
#[derive(Deserialize)]
struct Rollup {
    state: String,
}
#[derive(Deserialize)]
struct Envelope<D> {
    data: Option<D>,
    errors: Option<Vec<serde_json::Value>>,
}
#[derive(Deserialize)]
struct SuitesData {
    repository: Option<SuitesRepository>,
}
#[derive(Deserialize)]
struct SuitesRepository {
    object: Option<SuitesHead>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SuitesHead {
    check_suites: Suites,
}
#[derive(Deserialize)]
struct Data {
    repository: Option<Repository>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Repository {
    default_branch_ref: Option<DefaultBranch>,
    pull_request: Option<Pull>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pull {
    head_ref_oid: String,
    base_ref_name: String,
    title: String,
    body: Option<String>,
    is_draft: bool,
    merge_state_status: String,
    updated_at: String,
    last_edited_at: Option<String>,
    additions: Option<u64>,
    deletions: Option<u64>,
    labels: Paged,
    review_threads: Threads,
    reviews: Count,
    comments: Count,
    commits: Commits,
    timeline_items: Timeline,
    retargets: Retargets,
    renames: Retargets,
}
#[derive(Deserialize)]
/// The last timeline event of one kind, when it happened.
struct Retargets {
    nodes: Vec<Retarget>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Retarget {
    created_at: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Paged {
    page_info: More,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct More {
    has_next_page: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Threads {
    page_info: More,
    nodes: Vec<Thread>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Thread {
    id: String,
    is_resolved: bool,
    path: Option<String>,
    line: Option<u64>,
    original_line: Option<u64>,
    comments: ThreadComments,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadComments {
    page_info: More,
    nodes: Vec<ThreadNode>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadNode {
    author: Option<Account>,
    body: String,
    pull_request_review: Option<ReviewId>,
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
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Count {
    total_count: usize,
}
#[derive(Deserialize)]
struct Commits {
    nodes: Vec<CommitNode>,
}
#[derive(Deserialize)]
struct CommitNode {
    commit: Head,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Head {
    oid: String,
    check_suites: Suites,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Suites {
    page_info: Cursor,
    nodes: Vec<SuiteNode>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Cursor {
    has_next_page: bool,
    end_cursor: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SuiteNode {
    database_id: u64,
    created_at: String,
    status: String,
    conclusion: Option<String>,
    app: Option<App>,
    workflow_run: Option<Run>,
}
#[derive(Deserialize)]
struct App {
    slug: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Run {
    database_id: Option<u64>,
    file: Option<File>,
    workflow: Flow,
}
#[derive(Deserialize)]
struct File {
    path: String,
}
#[derive(Deserialize)]
struct Flow {
    id: String,
    name: String,
}

impl Api {
    /// The answer to a GraphQL `query` about `repo`, its call cut off at
    /// what's `left` of its read.
    fn query<D: serde::de::DeserializeOwned>(
        &self,
        repo: &str,
        query: &str,
        variables: serde_json::Value,
        left: Duration,
    ) -> Result<D, ApiError> {
        let url = self.graphql();
        let mut response = self
            .agent
            .post(&url)
            .header("Authorization", &format!("Bearer {}", self.token(repo)?))
            .config()
            .timeout_global(self.cut(left))
            .build()
            .send_json(serde_json::json!({"query": query, "variables": variables}))
            .map_err(|e| unreachable(&url, e))?;
        if !response.status().is_success() {
            return Err(self.failed(&url, &mut response));
        }
        let wait = waited(&response);
        let body = read(&url, &mut response)?;
        let envelope: Envelope<D> = parse(&url, &body)?;
        if let Some(errors) = envelope.errors.filter(|e| !e.is_empty()) {
            return Err(if let Some(limit) = super::limit::graphql(&errors, wait) {
                self.met(limit)
            } else {
                ApiError::new("GitHub GraphQL returned errors instead of a complete snapshot")
                    .with_cause(super::ApiCause::GraphQlErrors)
            });
        }
        envelope.data.ok_or_else(|| {
            ApiError::new("GitHub GraphQL returned no data")
                .with_cause(super::ApiCause::GraphQlErrors)
        })
    }

    /// GitHub's GraphQL endpoint beside this REST root, Enterprise's too.
    pub(super) fn graphql(&self) -> String {
        if let Some(root) = self.base.strip_suffix("/api/v3") {
            format!("{root}/api/graphql")
        } else {
            format!("{}/graphql", self.base)
        }
    }
}

impl Read for Api {
    fn limited(&self) -> Option<ApiError> {
        Api::limited(self)
    }

    fn issues(&self, repo: &str) -> Result<Vec<crate::flow::Issue>, ApiError> {
        self.get(&format!(
            "/repos/{repo}/issues?state=all&sort=created&direction=desc&per_page=100"
        ))
    }

    fn pushes(&self, repo: &str, branch: &str) -> Result<BTreeMap<String, User>, ApiError> {
        #[derive(Deserialize)]
        struct Push {
            after: String,
            activity_type: String,
            actor: Option<User>,
        }
        let encoded = super::percent_encode(branch);
        // Every kind of record that puts a head on the branch: a force push
        // or the branch's creation is no `push` record. Only the newest page:
        // what's read of it is the current head's, never older history.
        let records: Vec<Push> = self.get(&format!(
            "/repos/{repo}/activity?ref=refs%2Fheads%2F{encoded}&direction=desc&per_page=100"
        ))?;
        let mut result = BTreeMap::new();
        for p in records {
            if !matches!(
                p.activity_type.as_str(),
                "push" | "force_push" | "branch_creation"
            ) {
                continue;
            }
            if let Some(actor) = p.actor {
                result.entry(p.after).or_insert(actor);
            }
        }
        Ok(result)
    }

    fn snapshot(&self, repo: &str, number: u64) -> Result<Snapshot, ApiError> {
        let (owner, name) = repo
            .split_once('/')
            .ok_or_else(|| ApiError::new("repository is not owner/name"))?;
        // The PR and its head's first page of check suites, then the rest
        // of them a page at a time: one read, under one deadline.
        let mut first = None;
        let mut cursor: Option<String> = None;
        let mut head = String::new();
        let nodes = paged(
            &format!("{repo}#{number}'s snapshot"),
            self.read_for,
            |page, left| {
                let suites = if page == 1 {
                    let data: Data = self.query(
                        repo,
                        QUERY,
                        serde_json::json!({"owner":owner,"name":name,"number":number}),
                        left,
                    )?;
                    let mut repository = data.repository.ok_or_else(|| {
                        ApiError::new("GitHub did not return the repository snapshot")
                    })?;
                    let p = repository
                        .pull_request
                        .as_mut()
                        .ok_or_else(|| ApiError::new("GitHub did not return the PR snapshot"))?;
                    head.clone_from(&p.head_ref_oid);
                    let commits = std::mem::take(&mut p.commits.nodes);
                    first = Some(repository);
                    let mut suites = None;
                    for node in commits {
                        if node.commit.oid != head {
                            return Err(ApiError::new("PR moved within its GraphQL snapshot"));
                        }
                        suites = Some(node.commit.check_suites);
                    }
                    match suites {
                        Some(suites) => suites,
                        None => {
                            return Ok(Page {
                                items: Vec::new(),
                                more: false,
                            });
                        }
                    }
                } else {
                    let data: SuitesData = self.query(
                        repo,
                        SUITES,
                        serde_json::json!({"owner":owner,"name":name,"head":head,"after":cursor}),
                        left,
                    )?;
                    data.repository
                        .and_then(|r| r.object)
                        .ok_or_else(|| {
                            ApiError::new("GitHub did not return the head's check suites")
                        })?
                        .check_suites
                };
                let more = suites.page_info.has_next_page;
                if more {
                    let next = suites.page_info.end_cursor;
                    if next.is_none() || next == cursor {
                        return Err(ApiError::new("check suites' pages did not advance"));
                    }
                    cursor = next;
                }
                Ok(Page {
                    items: suites.nodes,
                    more,
                })
            },
        )?;
        let repository = first.expect("a paged read reads its first page");
        let default_branch = repository.default_branch_ref.and_then(|b| {
            b.target.map(|t| BaseObservation {
                name: b.name,
                head: t.oid,
                ci: match t.status_check_rollup.as_ref().map(|r| r.state.as_str()) {
                    Some("FAILURE") => Ci::Red,
                    Some("SUCCESS") => Ci::Green,
                    _ => Ci::Pending,
                },
            })
        });
        let p = repository
            .pull_request
            .expect("the first page holds the PR");
        let mut suites = BTreeMap::new();
        // When GitHub got the head, as near as it says: the earliest check
        // suite on it, each App that checks the repo getting one as the
        // push comes in. A commit's own dates say when it was made.
        let mut pushed: Option<u64> = None;
        for s in nodes {
            let at = crate::flow::reviews::timestamp(&s.created_at)?;
            pushed = Some(pushed.map_or(at, |p| p.min(at)));
            suites.insert(
                s.database_id,
                Suite {
                    status: s.status.to_lowercase(),
                    conclusion: s.conclusion.map(|s| s.to_lowercase()),
                    app: s.app.map_or_else(String::new, |a| a.slug),
                    workflow: s.workflow_run.map(|r| Workflow {
                        id: r.workflow.id,
                        name: r.workflow.name,
                        path: r.file.map(|f| f.path),
                        run: r.database_id,
                    }),
                },
            );
        }
        let mut resolved_reviews = std::collections::BTreeSet::new();
        let mut unresolved_reviews = std::collections::BTreeSet::new();
        for t in &p.review_threads.nodes {
            if let Some(id) = t
                .comments
                .nodes
                .first()
                .and_then(|c| c.pull_request_review.as_ref())
                .map(|r| r.database_id)
            {
                if t.is_resolved {
                    resolved_reviews.insert(id);
                } else {
                    unresolved_reviews.insert(id);
                }
            }
        }
        resolved_reviews.retain(|id| !unresolved_reviews.contains(id));
        let mut rebase_removed = Vec::new();
        let mut oldest = None;
        for event in p.timeline_items.nodes {
            let at = crate::flow::reviews::timestamp(&event.created_at)?;
            oldest.get_or_insert(at);
            if event.label.is_some_and(|l| l.name == "rebase")
                || event
                    .previous_title
                    .is_some_and(|t| t.starts_with("rebase!"))
            {
                rebase_removed.push(at);
            }
        }
        Ok(Snapshot {
            default_branch,
            rebase_removed,
            timeline_cut_at: if p.timeline_items.page_info.has_previous_page {
                oldest
            } else {
                None
            },
            revision: Revision::for_parts(
                p.head_ref_oid,
                p.base_ref_name,
                &p.title,
                p.body.as_deref().unwrap_or(""),
            ),
            draft: p.is_draft,
            complete: !p.labels.page_info.has_next_page
                && !p.review_threads.page_info.has_next_page
                && !p
                    .review_threads
                    .nodes
                    .iter()
                    .any(|t| t.comments.page_info.has_next_page)
                && p.reviews.total_count <= 100
                && p.comments.total_count <= 100,
            merge_state: p.merge_state_status,
            diff: p
                .additions
                .zip(p.deletions)
                .map(|(a, d)| a.saturating_add(d)),
            open_threads: p
                .review_threads
                .nodes
                .iter()
                .filter(|t| !t.is_resolved)
                .count() as u32,
            threads: p
                .review_threads
                .nodes
                .into_iter()
                .map(|t| {
                    let review = t
                        .comments
                        .nodes
                        .first()
                        .and_then(|c| c.pull_request_review.as_ref())
                        .map(|r| r.database_id);
                    let thread = ReviewThread {
                        review,
                        resolved: t.is_resolved,
                        path: t.path.unwrap_or_default(),
                        // An outdated thread has no line on the head: the
                        // line it was opened on is where it points.
                        line: t.line.or(t.original_line),
                        comments: t
                            .comments
                            .nodes
                            .into_iter()
                            .map(ThreadComment::from)
                            .collect(),
                    };
                    (t.id, thread)
                })
                .collect(),
            resolved_reviews,
            since: crate::flow::reviews::Since {
                // `lastEditedAt` dates only the body's edits; a rename is
                // its own timeline event, and the title is as much the
                // claim a review read.
                edited: p
                    .last_edited_at
                    .as_deref()
                    .into_iter()
                    .chain(p.renames.nodes.last().map(|r| r.created_at.as_str()))
                    .map(crate::flow::reviews::timestamp)
                    .collect::<Result<Vec<_>, _>>()?
                    .into_iter()
                    .max(),
                retargeted: p
                    .retargets
                    .nodes
                    .last()
                    .map(|r| crate::flow::reviews::timestamp(&r.created_at))
                    .transpose()?,
                pushed,
            },
            updated_at: crate::flow::reviews::timestamp(&p.updated_at)?,
            suites,
        })
    }
    fn workflow_runs(
        &self,
        repo: &str,
        workflow: &str,
        since: u64,
    ) -> Result<Vec<WorkflowRun>, ApiError> {
        #[derive(Deserialize)]
        struct Runs {
            total_count: usize,
            workflow_runs: Vec<WorkflowRun>,
        }
        // Bounded by time, because a filtered listing is cut at a thousand
        // results however many pages are read. Anything cut short is an
        // error: absence is never inferred from an incomplete listing.
        let from = jiff::Timestamp::from_second(i64::try_from(since).unwrap_or(0))
            .map_err(|_| ApiError::new("workflow run window is out of range"))?
            .strftime("%Y-%m-%dT%H:%M:%SZ");
        let path = format!(
            "/repos/{repo}/actions/workflows/{workflow}/runs?event=workflow_dispatch&created=%3E%3D{from}"
        );
        let mut total = 0;
        let all = crate::api::paged(&path, self.read_for, |page, left| {
            let got: Runs = self.get_within(&format!("{path}&per_page=100&page={page}"), left)?;
            total = got.total_count;
            let more = got.workflow_runs.len() == crate::api::PER_PAGE;
            Ok(crate::api::Page {
                items: got.workflow_runs,
                more,
            })
        })?;
        if all.len() < total {
            return Err(ApiError::new(format!(
                "workflow {workflow}'s runs: GitHub listed {} of {total}",
                all.len()
            )));
        }
        Ok(all)
    }

    fn dispatched_run(&self, repo: &str, run: u64) -> Result<Option<WorkflowRun>, ApiError> {
        self.get_found(&format!("/repos/{repo}/actions/runs/{run}"))
    }
}
