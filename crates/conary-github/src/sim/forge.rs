//! The simulated GitHub behind every trait the code talks to GitHub
//! through, answering as GitHub's REST API does.

use serde_json::{Value, json};

use conary_core::policy::Paths;

use crate::api::{
    Annotation, ApiError, CheckRun, Commit, Comparison, Event, PER_PAGE, Page, PullRequest, Pulls,
    READ_FOR, Review, Source, Status, compared, paged,
};
use crate::attest::{Actions, Artifact, Job, Key, testing};
use crate::branches::{Branches, Merged};
use crate::train::{CONTEXT, Forge, Mark, PrMerge, WorkflowRun};
use crate::undo::Reverts;

use super::faults::{Asked, Call};
use super::{FRESH, Hub, RepoKey, STEWARD, World, fixtures, parse};

/// GitHub's 404, with its cause as [`crate::Api`] gives it.
pub(super) fn not_found(what: impl std::fmt::Display) -> ApiError {
    ApiError::new(format!("{what}: Not Found")).with_cause(crate::api::ApiCause::HttpStatus(404))
}

fn repo_of<'a>(w: &'a World, repo: &str) -> Result<&'a super::Repo, ApiError> {
    w.repos.get(repo).ok_or_else(|| not_found(repo))
}

impl Source for Hub {
    fn diff(&self, repo: &str, base: &str, head: &str) -> Result<String, ApiError> {
        self.read(Asked::new(Call::Diff, repo), &[repo, base, head], |w| {
            w.diffs
                .get(&(base.into(), head.into()))
                .cloned()
                .ok_or_else(|| ApiError::new("diff unavailable"))
        })
    }
    fn comments(&self, repo: &str, pr: u64) -> Result<Vec<crate::api::Comment>, ApiError> {
        let n = pr.to_string();
        self.read_pages(Asked::new(Call::Comments, repo).pr(pr), &[repo, &n], |w| {
            Ok(repo_of(w, repo)?
                .comments
                .get(&pr)
                .into_iter()
                .flatten()
                .collect())
        })
    }
    fn compare_commits(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<crate::api::History, ApiError> {
        self.read(
            Asked::new(Call::CompareCommits, repo),
            &[repo, base, head],
            |w| {
                let excluded: std::collections::BTreeSet<_> =
                    w.ancestors(base).into_iter().collect();
                let mut commits = w
                    .ancestors(head)
                    .into_iter()
                    .filter(|c| !excluded.contains(c))
                    .map(|c| w.commit_record(repo, &c))
                    .collect::<Result<Vec<_>, _>>()?;
                let limit = w
                    .history_limits
                    .get(&(base.into(), head.into()))
                    .copied()
                    .unwrap_or(usize::MAX);
                // Oldest first, as GitHub lists them.
                commits.reverse();
                let complete = commits.len() <= limit;
                commits.truncate(limit);
                Ok(crate::api::History { commits, complete })
            },
        )
    }
    fn pull(&self, repo: &str, number: u64) -> Result<PullRequest, ApiError> {
        let n = number.to_string();
        self.read(Asked::new(Call::Pull, repo).pr(number), &[repo, &n], |w| {
            let mut p = repo_of(w, repo)?
                .pulls
                .get(&number)
                .cloned()
                .ok_or_else(|| not_found(format!("#{number}")))?;
            if p["state"] == "open"
                && p["merge_commit_sha"].is_null()
                && let Some((sha, _, _)) = w.preview(repo, number)
            {
                p["merge_commit_sha"] = json!(sha);
            }
            Ok(parse(&w.shown(&p)))
        })
    }

    fn pulls(&self, repo: &str, which: Pulls) -> Result<Vec<PullRequest>, ApiError> {
        let asked = Asked::new(Call::Pulls, repo);
        match which {
            Pulls::All => self.read_pages(asked, &[repo], |w| {
                Ok(repo_of(w, repo)?.pulls.values().collect())
            }),
            Pulls::Open => self.read_pages(asked, &[repo], |w| {
                let all = repo_of(w, repo)?.pulls.values();
                Ok(all.filter(|p| p["state"] == "open").collect())
            }),
            // One page, as GitHub's is.
            Pulls::RecentlyClosed => self.read(asked, &[repo], |w| {
                let all = repo_of(w, repo)?.pulls.values();
                Ok(all
                    .filter(|p| p["state"] == "closed")
                    .rev()
                    .map(|p| parse(&w.shown(p)))
                    .collect())
            }),
        }
    }

    fn check_runs(&self, repo: &str, sha: &str) -> Result<Vec<CheckRun>, ApiError> {
        self.read_pages(Asked::new(Call::CheckRuns, repo), &[repo, sha], |w| {
            Ok(w.checks.get(sha).into_iter().flatten().collect())
        })
    }

    fn annotations(&self, repo: &str, run: u64) -> Result<Vec<Annotation>, ApiError> {
        let id = run.to_string();
        self.read(Asked::new(Call::Annotations, repo), &[repo, &id], |w| {
            Ok(w.annotations.get(&run).cloned().unwrap_or_default())
        })
    }

    fn statuses(&self, repo: &str, sha: &str) -> Result<Vec<Status>, ApiError> {
        self.read_pages(Asked::new(Call::Statuses, repo), &[repo, sha], |w| {
            Ok(w.statuses.get(sha).into_iter().flatten().collect())
        })
    }

    fn reviews(&self, repo: &str, number: u64) -> Result<Vec<Review>, ApiError> {
        let n = number.to_string();
        self.read_pages(
            Asked::new(Call::Reviews, repo).pr(number),
            &[repo, &n],
            |w| {
                let r = repo_of(w, repo)?.reviews.get(&number);
                Ok(r.into_iter().flatten().collect())
            },
        )
    }

    fn commit(&self, repo: &str, sha: &str) -> Result<Commit, ApiError> {
        self.read(Asked::new(Call::Commit, repo), &[repo, sha], |w| {
            w.commit_record(repo, sha)
        })
    }

    fn commit_pulls(&self, repo: &str, sha: &str) -> Result<Vec<u64>, ApiError> {
        self.read(Asked::new(Call::CommitPulls, repo), &[repo, sha], |w| {
            Ok(repo_of(w, repo)?
                .linked
                .get(sha)
                .cloned()
                .unwrap_or_default())
        })
    }

    fn timeline(&self, repo: &str, number: u64) -> Result<Vec<Event>, ApiError> {
        let n = number.to_string();
        self.read_pages(
            Asked::new(Call::Timeline, repo).pr(number),
            &[repo, &n],
            |w| {
                let t = repo_of(w, repo)?.timeline.get(&number);
                Ok(t.into_iter().flatten().collect())
            },
        )
    }

    fn merge_base(&self, repo: &str, a: &str, b: &str) -> Result<String, ApiError> {
        self.read(Asked::new(Call::MergeBase, repo), &[repo, a, b], |w| {
            w.merge_base(a, b)
                .ok_or_else(|| not_found(format!("{a}...{b}")))
        })
    }

    fn files(&self, repo: &str, base: &str, head: &str) -> Result<Paths, ApiError> {
        self.read(Asked::new(Call::Files, repo), &[repo, base, head], |w| {
            let fork = w
                .merge_base(base, head)
                .ok_or_else(|| not_found(format!("{base}...{head}")))?;
            let files = w.compare(base, head).unwrap_or_default();
            let mut v = fixtures::compare();
            v["merge_base_commit"]["sha"] = json!(fork);
            v["files"] = json!(
                files
                    .iter()
                    .map(|t| json!({
                        "filename": t.path,
                        "previous_filename": t.from,
                        "status": if t.from.is_some() {"renamed"} else { "modified" },
                    }))
                    .collect::<Vec<_>>()
            );
            Ok(compared(parse::<Comparison>(&v).files))
        })
    }
}

/// A check run's job ran in the run of ten times its id, on a fresh
/// runner of its own unless a test says otherwise, and an artifact's id is
/// its run's and its place among them.
impl Actions for Hub {
    fn job(&self, repo: &str, job: u64) -> Result<Option<Job>, ApiError> {
        let n = job.to_string();
        self.read(Asked::new(Call::Job, repo), &[repo, &n], |w| {
            Ok(Some(Job {
                run_id: job * 10,
                run_attempt: w.attempt(job),
                runner_name: Some(
                    w.runners
                        .get(&job)
                        .cloned()
                        .unwrap_or_else(|| format!("{FRESH}{job}")),
                ),
            }))
        })
    }

    fn artifacts(&self, repo: &str, run: u64) -> Result<Vec<Artifact>, ApiError> {
        let n = run.to_string();
        self.read(Asked::new(Call::Artifacts, repo), &[repo, &n], |w| {
            Ok(w.artifacts
                .get(&(run / 10))
                .into_iter()
                .flatten()
                .enumerate()
                .map(|(i, (name, _))| Artifact {
                    id: run * 10 + i as u64,
                    name: name.clone(),
                    expired: w.expired.contains(&(run / 10)),
                })
                .collect())
        })
    }

    fn artifact(&self, repo: &str, id: u64) -> Result<Vec<u8>, ApiError> {
        let n = id.to_string();
        self.read(Asked::new(Call::Artifact, repo), &[repo, &n], |w| {
            w.artifacts
                .get(&(id / 100))
                .and_then(|a| a.get((id % 100) as usize))
                .map(|a| a.1.clone())
                .ok_or_else(|| not_found(format!("artifact {id}")))
        })
    }

    fn keys(&self) -> Result<Vec<Key>, ApiError> {
        self.read(Asked::new(Call::Keys, ""), &[], |_| {
            Ok(vec![testing::key()])
        })
    }
}

impl Branches for Hub {
    fn default_branch(&self, repo: &str) -> Result<String, ApiError> {
        self.read(Asked::new(Call::DefaultBranch, repo), &[repo], |w| {
            Ok(repo_of(w, repo)?.default.clone())
        })
    }

    fn branch(&self, repo: &str, name: &str) -> Result<Option<String>, ApiError> {
        self.read(Asked::new(Call::Branch, repo), &[repo, name], |w| {
            Ok(repo_of(w, repo)?.branches.get(name).cloned())
        })
    }

    fn branches(&self, repo: &str, prefix: &str) -> Result<Vec<String>, ApiError> {
        self.read(Asked::new(Call::Branches, repo), &[repo, prefix], |w| {
            Ok(repo_of(w, repo)?
                .branches
                .keys()
                .filter(|n| n.starts_with(prefix))
                .cloned()
                .collect())
        })
    }

    fn create_branch(&self, repo: &str, name: &str, sha: &str) -> Result<(), ApiError> {
        self.write(
            Asked::new(Call::CreateBranch, repo),
            &[repo, name, sha],
            || {
                if self.branch_at(repo, name).is_some() {
                    return Err(ApiError::new(format!("{name}: Reference already exists")));
                }
                if !self.world.borrow().commits.contains_key(sha) {
                    return Err(ApiError::new(format!("{sha}: Object does not exist")));
                }
                self.set_branch(repo, name, sha);
                Ok(())
            },
        )
    }

    fn delete_branch(&self, repo: &str, name: &str) -> Result<(), ApiError> {
        self.write(Asked::new(Call::DeleteBranch, repo), &[repo, name], || {
            self.remove_branch(repo, name);
            Ok(())
        })
    }

    fn merge(&self, repo: &str, into: &str, head: &str, message: &str) -> Result<Merged, ApiError> {
        self.write(
            Asked::new(Call::Merge, repo),
            &[repo, into, head, message],
            || {
                if self.branch_at(repo, into).is_none() {
                    return Err(not_found(format!("branch {into}")));
                }
                Ok(match self.merge_into(repo, into, head) {
                    Ok(None) => Merged::Already,
                    Ok(Some(sha)) => Merged::Commit {
                        tree: self.tree_at(&sha),
                        sha,
                    },
                    Err(()) => Merged::Conflict,
                })
            },
        )
    }

    fn tree(&self, repo: &str, sha: &str) -> Result<String, ApiError> {
        self.read(Asked::new(Call::Tree, repo), &[repo, sha], |w| {
            if let Some(c) = w.commits.get(sha) {
                return Ok(super::tree_of(&super::names(&c.patches)));
            }
            w.preview_for(repo, sha)
                .map(|(_, patches)| super::tree_of(&super::names(&patches)))
                .ok_or_else(|| not_found(sha))
        })
    }
}

impl Reverts for Hub {
    fn make_commit(
        &self,
        repo: &str,
        tree: &str,
        parent: &str,
        message: &str,
    ) -> Result<String, ApiError> {
        self.write(
            Asked::new(Call::MakeCommit, repo),
            &[repo, tree, parent, message],
            || {
                let patches = self.world.borrow().trees.get(tree).cloned();
                let patches = patches.ok_or_else(|| not_found(format!("tree {tree}")))?;
                let sha = self.next_sha();
                self.commit_as(&sha, &[parent.into()], patches);
                self.world
                    .borrow_mut()
                    .made
                    .push((tree.into(), parent.into(), message.into()));
                Ok(sha)
            },
        )
    }

    fn open_pull(
        &self,
        repo: &str,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<u64, ApiError> {
        self.write(
            Asked::new(Call::OpenPull, repo),
            &[repo, head, base, title],
            || {
                let open = self.world.borrow().repos[repo]
                    .pulls
                    .values()
                    .any(|p| p["state"] == "open" && p["head"]["ref"] == head);
                if open {
                    return Err(ApiError::new("A pull request already exists"));
                }
                let sha = self
                    .branch_at(repo, head)
                    .ok_or_else(|| not_found(format!("branch {head}")))?;
                let number = self
                    .pull_numbers(repo)
                    .last()
                    .map_or(100, |n| (n + 1).max(100));
                self.pr(repo, number, &sha);
                self.world.borrow_mut().statuses.remove(&sha);
                self.edit_pull(repo, number, |p| {
                    p["title"] = json!(title);
                    p["body"] = json!(body);
                    p["user"] = fixtures::user(STEWARD, "Bot");
                    p["head"]["ref"] = json!(head);
                    p["base"]["ref"] = json!(base);
                });
                Ok(number)
            },
        )
    }

    fn pulls_from(&self, repo: &str, head: &str) -> Result<Vec<u64>, ApiError> {
        self.read(Asked::new(Call::PullsFrom, repo), &[repo, head], |w| {
            Ok(repo_of(w, repo)?
                .pulls
                .values()
                .filter(|p| p["head"]["ref"] == head)
                .filter_map(|p| p["number"].as_u64())
                .collect())
        })
    }
}

impl Forge for Hub {
    fn workflow_run(&self, repo: &str, run: u64) -> Result<WorkflowRun, ApiError> {
        let n = run.to_string();
        self.read(Asked::new(Call::WorkflowRun, repo), &[repo, &n], |w| {
            Ok(w.workflow_run_for(repo, run))
        })
    }

    fn rerun(&self, repo: &str, run: u64) -> Result<(), ApiError> {
        self.write(
            Asked::new(Call::FlowRerun, repo),
            &[repo, &run.to_string()],
            || {
                let suite = self
                    .world
                    .borrow()
                    .suite_of(repo, run)
                    .ok_or_else(|| ApiError::new("Not Found").saying("Not Found"))?;
                self.run_all_again(suite);
                Ok(())
            },
        )
    }

    fn mark(
        &self,
        repo: &str,
        sha: &str,
        mark: Mark,
        description: &str,
        url: Option<&str>,
    ) -> Result<(), ApiError> {
        let asked = Asked::new(Call::Mark, repo).mark(mark);
        self.write(asked, &[repo, sha, description], || {
            let state = match mark {
                Mark::Landing => "success",
                Mark::Waiting => "pending",
                Mark::Red => "failure",
                Mark::Refused => "error",
            };
            let at = self.now();
            self.post_status(
                sha,
                super::built(
                    fixtures::status(),
                    &json!({"context": CONTEXT, "state": state, "description": description,
                            "target_url": url, "created_at": at,
                            "creator": fixtures::user(STEWARD, "Bot")}),
                ),
            );
            Ok(())
        })
    }

    fn land(
        &self,
        repo: &str,
        pr: u64,
        head: &str,
        message: &crate::train::Message,
    ) -> Result<PrMerge, ApiError> {
        let n = pr.to_string();
        self.write(
            Asked::new(Call::Land, repo).pr(pr),
            &[repo, &n, head, &message.title, &message.body],
            || {
                let refused = self
                    .world
                    .borrow()
                    .refused
                    .get(&(RepoKey::new(repo), pr))
                    .cloned();
                if let Some(why) = refused {
                    return Ok(PrMerge::Refused(why));
                }
                let p: Value = self.pull_json(repo, pr);
                if p["head"]["sha"] != head {
                    return Ok(PrMerge::Refused("Head branch was modified".into()));
                }
                if p["state"] != "open" {
                    return Ok(PrMerge::Refused("Pull Request is not mergeable".into()));
                }
                Ok(match self.squash(repo, pr, head, message) {
                    Ok(_) => PrMerge::Merged,
                    Err(why) => PrMerge::Refused(why),
                })
            },
        )
    }
}

impl crate::flow::Read for Hub {
    fn limited(&self) -> Option<ApiError> {
        self.faults.stop.met()
    }

    fn issues(&self, repo: &str) -> Result<Vec<crate::flow::Issue>, ApiError> {
        self.read(Asked::new(Call::Issues, repo), &[repo], |w| {
            Ok(repo_of(w, repo)?
                .issues
                .iter()
                .rev()
                .take(100)
                .map(|i| parse(&w.shown(i)))
                .collect())
        })
    }

    fn pushes(
        &self,
        repo: &str,
        branch: &str,
    ) -> Result<std::collections::BTreeMap<String, crate::api::User>, ApiError> {
        self.read(Asked::new(Call::Pushes, repo), &[repo, branch], |w| {
            Ok((w.pushes.get(&(RepoKey::new(repo), branch.into())))
                .into_iter()
                .flatten()
                .map(|(head, by)| (head.clone(), w.shown_user(by)))
                .collect())
        })
    }

    fn workflow_runs(
        &self,
        repo: &str,
        workflow: &str,
        _since: u64,
    ) -> Result<Vec<crate::api::WorkflowRun>, ApiError> {
        self.read(
            Asked::new(Call::WorkflowRuns, repo),
            &[repo, workflow],
            |w| {
                if w.list_incomplete {
                    return Err(ApiError::new("workflow runs: GitHub listed 1000 of 1500"));
                }
                Ok(w.workflow_runs
                    .get(&RepoKey::new(repo))
                    .into_iter()
                    .flatten()
                    .filter(|r| r["workflow"] == workflow)
                    .take(w.list_cap.unwrap_or(usize::MAX))
                    .map(parse)
                    .collect())
            },
        )
    }

    fn dispatched_run(
        &self,
        repo: &str,
        run: u64,
    ) -> Result<Option<crate::api::WorkflowRun>, ApiError> {
        self.read(
            Asked::new(Call::WorkflowRuns, repo),
            &[repo, &run.to_string()],
            |w| {
                Ok(w.workflow_runs
                    .get(&RepoKey::new(repo))
                    .into_iter()
                    .flatten()
                    .find(|r| r["id"] == run)
                    .map(parse))
            },
        )
    }

    /// The PR and its head's first page of check suites in one call, as
    /// GitHub's query answers, then the rest a page at a time, on that
    /// head, through the pager the API reads GitHub's with.
    fn snapshot(&self, repo: &str, number: u64) -> Result<crate::flow::Snapshot, ApiError> {
        let n = number.to_string();
        let mut first = None;
        let mut head = String::new();
        let suites = paged(&format!("flow #{number}"), READ_FOR, |page, _| {
            if page == 1 {
                let snapshot = self.read(
                    Asked::new(Call::FlowSnapshot, repo).pr(number),
                    &[repo, &n],
                    |w| {
                        let mut snapshot = repo_of(w, repo)?
                            .flow
                            .get(&number)
                            .cloned()
                            .ok_or_else(|| not_found(format!("flow #{number}")))?;
                        for thread in snapshot.threads.values_mut() {
                            for comment in &mut thread.comments {
                                *comment = super::flow::read_back(w, comment);
                            }
                        }
                        if snapshot.default_branch.is_none() {
                            snapshot.default_branch = w.base_observation(repo);
                        }
                        snapshot.suites = suites(w, &snapshot.suites, &snapshot.revision.head);
                        Ok(snapshot)
                    },
                );
                let mut snapshot = snapshot?;
                head.clone_from(&snapshot.revision.head);
                let all = std::mem::take(&mut snapshot.suites);
                first = Some(snapshot);
                Ok(suite_page(all, 1))
            } else {
                self.read(
                    Asked::new(Call::CheckSuites, repo).pr(number),
                    &[repo, &head],
                    |w| {
                        let named = &repo_of(w, repo)?
                            .flow
                            .get(&number)
                            .ok_or_else(|| not_found(format!("flow #{number}")))?
                            .suites;
                        Ok(suite_page(suites(w, named, &head), page))
                    },
                )
            }
        })?;
        let mut snapshot = first.expect("a paged read reads its first page");
        snapshot.suites = suites.into_iter().collect();
        Ok(snapshot)
    }
}

/// Every suite of the head's check runs, as GitHub's snapshot holds them:
/// those a test `named`, and one it didn't is an App's that runs no
/// workflow.
fn suites(
    w: &World,
    named: &std::collections::BTreeMap<u64, crate::flow::Suite>,
    head: &str,
) -> std::collections::BTreeMap<u64, crate::flow::Suite> {
    let mut suites = named.clone();
    for run in w.checks.get(head).into_iter().flatten() {
        let Some(id) = run["check_suite"]["id"].as_u64() else {
            continue;
        };
        let suite = suites.entry(id).or_insert_with(|| crate::flow::Suite {
            status: "completed".into(),
            conclusion: None,
            app: String::new(),
            workflow: None,
        });
        if suite.app.is_empty() && run["status"] != "completed" {
            suite.status = "in_progress".into();
        }
    }
    suites
}

/// Page `n` of a head's suites, oldest first.
fn suite_page(
    all: std::collections::BTreeMap<u64, crate::flow::Suite>,
    n: usize,
) -> Page<(u64, crate::flow::Suite)> {
    let more = all.len() > n * PER_PAGE;
    Page {
        items: all
            .into_iter()
            .skip((n - 1) * PER_PAGE)
            .take(PER_PAGE)
            .collect(),
        more,
    }
}

impl Hub {
    pub(crate) fn flow_snapshot(&self, repo: &str, number: u64, snapshot: crate::flow::Snapshot) {
        self.world
            .borrow_mut()
            .repos
            .get_mut(repo)
            .expect("repo exists")
            .flow
            .insert(number, snapshot);
    }
}

impl Hub {
    pub(crate) fn flow_suites(
        &self,
        repo: &str,
        pr: u64,
        suites: std::collections::BTreeMap<u64, crate::flow::Suite>,
    ) {
        self.world
            .borrow_mut()
            .repos
            .get_mut(repo)
            .unwrap()
            .flow
            .get_mut(&pr)
            .unwrap()
            .suites = suites;
    }
    /// GitHub's notes on check run `run`, each at the failure level.
    pub(crate) fn annotations(&self, run: u64, messages: &[&str]) {
        self.annotate(
            run,
            &messages.iter().map(|m| ("failure", *m)).collect::<Vec<_>>(),
        );
    }
    /// GitHub's notes on check run `run`, each with its level.
    pub(crate) fn annotate(&self, run: u64, notes: &[(&str, &str)]) {
        self.world.borrow_mut().annotations.insert(
            run,
            notes
                .iter()
                .map(|(level, message)| Annotation {
                    level: (*level).into(),
                    message: (*message).into(),
                })
                .collect(),
        );
    }
}
