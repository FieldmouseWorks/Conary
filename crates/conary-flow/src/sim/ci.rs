//! Statuses and check runs on commits, and the attestations CI leaves
//! behind for the jobs that passed.

use serde_json::{Value, json};

use crate::attest::{ARTIFACT, FILE, testing};
use crate::train::Mark;

use super::{Hub, Posted, REMI, STEWARD, World, built, fixtures, parse};

/// Workflow runs, as the check runs on a commit tell of them: a suite is
/// one's, and each attempt a new run of each name in it.
impl World {
    /// The check run `id`, and the runs on its commit in its suite.
    fn suite_runs(&self, id: u64) -> Option<(&Value, Vec<&Value>)> {
        self.checks.values().find_map(|runs| {
            let run = runs.iter().find(|r| r["id"] == id)?;
            let suite = &run["check_suite"]["id"];
            let all = runs.iter().filter(|r| r["check_suite"]["id"] == *suite);
            Some((run, all.collect()))
        })
    }

    /// The attempt check run `id` is of.
    pub(super) fn attempt(&self, id: u64) -> u64 {
        self.suite_runs(id).map_or(1, |(run, all)| {
            let upto = all
                .iter()
                .filter(|r| r["name"] == run["name"] && r["id"].as_u64() <= Some(id));
            upto.count() as u64
        })
    }

    /// The workflow run of job `id`, as it stands.
    pub(super) fn workflow_run(&self, id: u64) -> crate::train::WorkflowRun {
        let all = self.suite_runs(id).map(|(_, all)| all).unwrap_or_default();
        self.workflow_run_from_runs(&all)
    }

    /// The workflow run `run` in `repo`, resolving through a named flow suite
    /// first and falling back to the `job * 10` convention.
    pub(super) fn workflow_run_for(&self, repo: &str, run: u64) -> crate::train::WorkflowRun {
        if let Some(suite) = self.suite_of(repo, run) {
            let all: Vec<&Value> = self
                .checks
                .values()
                .flatten()
                .filter(|r| r["check_suite"]["id"].as_u64() == Some(suite))
                .collect();
            if !all.is_empty() {
                return self.workflow_run_from_runs(&all);
            }
        }
        self.workflow_run(run / 10)
    }

    fn workflow_run_from_runs(&self, all: &[&Value]) -> crate::train::WorkflowRun {
        let attempts = all.iter().filter_map(|r| r["id"].as_u64());
        let done = all.iter().all(|r| r["status"] == "completed");
        crate::train::WorkflowRun {
            run_attempt: attempts.map(|i| self.attempt(i)).max().unwrap_or(1),
            status: if done { "completed" } else { "in_progress" }.into(),
        }
    }

    /// The suite of workflow run `run`: one a flow's snapshot names, else
    /// that of the job it's ten times the id of.
    pub(super) fn suite_of(&self, repo: &str, run: u64) -> Option<u64> {
        let named = self.repos.get(repo).and_then(|r| {
            r.flow.values().flat_map(|s| &s.suites).find_map(|(id, s)| {
                s.workflow
                    .as_ref()
                    .is_some_and(|w| w.run == Some(run))
                    .then_some(*id)
            })
        });
        named.or_else(|| self.suite_runs(run / 10)?.0["check_suite"]["id"].as_u64())
    }
}

impl Hub {
    /// The steward settles `sha`: its `review-settled` status, a success.
    pub(crate) fn settle(&self, sha: &str) {
        self.post_status(
            sha,
            built(
                fixtures::status(),
                &json!({"context": "review-settled", "state": "success", "target_url": null,
                   "description": "settled",
                   "created_at": "2026-10-29T10:00:00Z",
                   "creator": fixtures::user(STEWARD, "Bot")}),
            ),
        );
    }

    /// Posts a status on `sha`, newest of all, as a test writes GitHub's
    /// answer.
    pub(crate) fn post_status(&self, sha: &str, v: Value) {
        self.world
            .borrow_mut()
            .statuses
            .entry(sha.into())
            .or_default()
            .insert(0, v);
    }

    /// The statuses on `sha` are `statuses`, newest first, as a test writes
    /// GitHub's answer.
    pub(crate) fn put_statuses(&self, sha: &str, statuses: Value) {
        self.world.borrow_mut().statuses.remove(sha);
        for s in statuses.as_array().unwrap().iter().rev() {
            self.post_status(sha, s.clone());
        }
    }

    /// Every status on `sha`, newest first, as GitHub lists them.
    pub(crate) fn statuses_json(&self, sha: &str) -> Value {
        let all = self.world.borrow().statuses.get(sha).cloned();
        Value::Array(all.unwrap_or_default())
    }

    /// Everything on `sha` but the train's own statuses, newest first.
    pub(crate) fn others_statuses(&self, sha: &str) -> Value {
        let all = self.world.borrow().statuses.get(sha).cloned();
        Value::Array(
            all.into_iter()
                .flatten()
                .filter(|s| s["context"] != crate::train::CONTEXT)
                .collect(),
        )
    }

    /// Every status the train posted, oldest first.
    pub(crate) fn marks(&self) -> Vec<Posted> {
        let w = self.world.borrow();
        let mut all: Vec<(String, Posted)> = Vec::new();
        for (sha, statuses) in &w.statuses {
            for s in statuses
                .iter()
                .filter(|s| s["context"] == crate::train::CONTEXT)
            {
                let mark = match s["state"].as_str() {
                    Some("success") => Mark::Landing,
                    Some("pending") => Mark::Waiting,
                    Some("failure") => Mark::Red,
                    _ => Mark::Refused,
                };
                all.push((
                    s["created_at"].as_str().unwrap().into(),
                    Posted {
                        sha: sha.clone(),
                        mark,
                        description: s["description"].as_str().unwrap_or("").into(),
                        url: s["target_url"].as_str().map(str::to_owned),
                    },
                ));
            }
        }
        all.sort_by(|a, b| a.0.cmp(&b.0));
        all.into_iter().map(|(_, p)| p).collect()
    }

    /// What the train's statuses said became of each head, as (commit,
    /// mark): landing, red or refused, the pending ones aside.
    pub(crate) fn marked(&self) -> Vec<(String, Mark)> {
        self.marks()
            .into_iter()
            .filter(|p| p.mark != Mark::Waiting)
            .map(|p| (p.sha, p.mark))
            .collect()
    }

    /// The train's latest status on a commit.
    pub(crate) fn latest(&self, sha: &str) -> Option<Mark> {
        self.marks()
            .into_iter()
            .rev()
            .find(|p| p.sha == sha)
            .map(|p| p.mark)
    }

    /// The next check run id: GitHub's are unique.
    pub(crate) fn run_id(&self) -> u64 {
        let mut w = self.world.borrow_mut();
        w.runs += 1;
        w.runs
    }

    /// CI on a commit: each check's name and conclusion, all completed,
    /// and each pass attested.
    /// One check suite of the commit's, as GitHub Actions makes one for
    /// a workflow's run on it.
    pub(crate) fn ci(&self, sha: &str, runs: &[(&str, &str)]) {
        let suite = u64::from_str_radix(&sha[sha.len() - 8..], 16).unwrap_or(1);
        let runs: Vec<Value> = runs
            .iter()
            .enumerate()
            .map(|(i, (name, conclusion))| {
                built(
                    fixtures::check_run(),
                    &json!({"id": self.run_id(), "name": name, "status": "completed",
                            "conclusion": conclusion,
                            "html_url": format!("https://github.com/FieldmouseWorks/remi/actions/runs/{i}"),
                            "started_at": format!("2026-10-29T11:0{i}:00Z"),
                            "check_suite": {"id": suite}}),
                )
            })
            .collect();
        self.put_checks(sha, Value::Array(runs));
        self.attest_passes(sha);
    }

    /// One more completed check run on `sha`, its job in a run of its own,
    /// reporting `text` if anything, and attested by nothing yet: its id.
    pub(crate) fn check_run(
        &self,
        sha: &str,
        name: &str,
        conclusion: &str,
        text: Option<&str>,
    ) -> u64 {
        let id = self.run_id();
        self.add_check(
            sha,
            built(
                fixtures::check_run(),
                &json!({"id": id, "name": name, "status": "completed",
                        "conclusion": conclusion, "check_suite": {"id": id},
                        "output": {"text": text}}),
            ),
        );
        id
    }

    /// The check runs on `sha` are `runs`, as a test writes GitHub's
    /// answer.
    pub(crate) fn put_checks(&self, sha: &str, runs: Value) {
        let runs = runs.as_array().unwrap().clone();
        self.world.borrow_mut().checks.insert(sha.into(), runs);
    }

    /// GitHub running a suite's latest runs again: when `failed_only` is true,
    /// only the jobs that didn't pass (partial `rerun-failed-jobs`); otherwise
    /// every job in the suite (full workflow `rerun`), preserving single-attempt
    /// cohesion.
    pub(crate) fn run_again(&self, suite: u64) {
        self.requeue_suite(suite, true);
    }

    /// Full workflow rerun: re-queues the latest completed run of every job in
    /// `suite`, advancing `run_attempt` cohesively for all jobs in the run.
    pub(crate) fn run_all_again(&self, suite: u64) {
        self.requeue_suite(suite, false);
    }

    fn requeue_suite(&self, suite: u64, failed_only: bool) {
        let mut w = self.world.borrow_mut();
        let mut id = w
            .checks
            .values()
            .flatten()
            .filter_map(|c| c["id"].as_u64())
            .max()
            .unwrap_or(0);
        for runs in w.checks.values_mut() {
            let mut latest: std::collections::BTreeMap<String, Value> =
                std::collections::BTreeMap::new();
            for c in runs
                .iter()
                .filter(|c| c["check_suite"]["id"].as_u64() == Some(suite))
            {
                let Some(name) = c["name"].as_str() else {
                    continue;
                };
                if latest
                    .get(name)
                    .is_none_or(|old| old["id"].as_u64() < c["id"].as_u64())
                {
                    latest.insert(name.to_owned(), c.clone());
                }
            }
            let again: Vec<Value> = latest
                .into_values()
                .filter(|c| {
                    c["status"] == "completed"
                        && (!failed_only
                            || !matches!(
                                c["conclusion"].as_str(),
                                Some("success" | "neutral" | "skipped")
                            ))
                })
                .map(|c| {
                    id += 1;
                    // GitHub's rerun is the same App's run, in its suite.
                    json!({
                        "id": id, "name": c["name"], "status": "queued",
                        "conclusion": null, "check_suite": {"id": suite},
                        "html_url": c["html_url"], "app": c["app"],
                    })
                })
                .collect();
            runs.extend(again);
        }
        w.runs = w.runs.max(id);
    }

    /// The runs queued on `sha` end with `conclusion`.
    pub(crate) fn finish_again(&self, sha: &str, conclusion: &str) {
        let mut w = self.world.borrow_mut();
        for c in w.checks.get_mut(sha).into_iter().flatten() {
            if c["status"] == "queued" {
                c["status"] = json!("completed");
                c["conclusion"] = json!(conclusion);
            }
        }
    }

    /// Someone runs `sha`'s runs that didn't pass again, and they end with
    /// `conclusion`.
    pub(crate) fn rerun_again(&self, sha: &str, conclusion: &str) {
        let suites: std::collections::BTreeSet<u64> = self
            .checks_on(sha)
            .iter()
            .filter_map(|r| r.check_suite.as_ref().map(|s| s.id))
            .collect();
        for suite in suites {
            self.run_again(suite);
        }
        self.finish_again(sha, conclusion);
    }

    /// What didn't pass on `sha` has had its second try and failed it.
    pub(crate) fn fails_again(&self, sha: &str) {
        self.rerun_again(sha, "failure");
    }

    /// One more check run on `sha`, as a test writes GitHub's answer.
    pub(crate) fn add_check(&self, sha: &str, v: Value) {
        self.world
            .borrow_mut()
            .checks
            .entry(sha.into())
            .or_default()
            .push(v);
    }

    /// A proof's producer answering on `sha` of `repo`, as a service posts
    /// its check run: `name` completed with `conclusion` and its signed
    /// statement of that result (`docs/ci-attestation.md`, service producer attestations), `pass` for
    /// a success, `fail` for a failure, of the check as `definition`
    /// defines it; or, with no conclusion, still running and saying nothing
    /// yet. Signed by [`testing::PRODUCER`], which a test's machine trusts
    /// as it chooses. It replaces the producer's earlier answer there under
    /// any spelling of `name`.
    pub(crate) fn produce(
        &self,
        repo: &str,
        sha: &str,
        name: &str,
        definition: Option<String>,
        conclusion: Option<&str>,
    ) {
        let text = conclusion.map(|c| {
            let tree = self.tree_at(sha);
            let mut s = testing::service_statement(repo, sha, &tree, name, &"0".repeat(64));
            s.definition = definition;
            s.result = if c == "success" { "pass" } else { "fail" }.into();
            crate::attest::service::sign(&s, &testing::producer_key())
        });
        if let Some(checks) = self.world.borrow_mut().checks.get_mut(sha) {
            checks.retain(|c| {
                c.get("check_suite").is_some()
                    || !c["name"]
                        .as_str()
                        .is_some_and(|n| n.eq_ignore_ascii_case(name))
            });
        }
        let id = self.run_id();
        let status = if conclusion.is_some() {
            "completed"
        } else {
            "in_progress"
        };
        self.add_check(
            sha,
            json!({"id": id, "name": name, "status": status, "conclusion": conclusion,
                   "output": {"text": text}}),
        );
    }

    pub(crate) fn remove_check(&self, sha: &str, name: &str) {
        if let Some(checks) = self.world.borrow_mut().checks.get_mut(sha) {
            checks.retain(|c| c["name"].as_str() != Some(name));
        }
    }
    pub(crate) fn remove_checks(&self, sha: &str) {
        self.world.borrow_mut().checks.remove(sha);
    }

    /// The check runs on `sha`, as GitHub lists them.
    pub(crate) fn checks_on(&self, sha: &str) -> Vec<crate::api::CheckRun> {
        let w = self.world.borrow();
        w.checks.get(sha).into_iter().flatten().map(parse).collect()
    }

    /// Each completed, successful run on a commit attested, as its job
    /// attests: its statement and token in an artifact of its run.
    pub(crate) fn attest_passes(&self, sha: &str) {
        for run in self
            .checks_on(sha)
            .iter()
            .filter(|r| r.conclusion.as_deref() == Some("success"))
        {
            self.attest(run.id, &self.attestation(sha, run.id));
        }
    }

    /// An honest attestation of a pass on a commit by its check run.
    pub(crate) fn attestation(&self, sha: &str, run: u64) -> String {
        let statement = testing::statement(sha, &self.tree_at(sha), "pass");
        let claims = testing::claims(REMI, sha, run, &statement);
        testing::file(&statement, &testing::token(&claims))
    }

    /// Keeps `file` as an attestation in a run's artifacts.
    pub(crate) fn attest(&self, run: u64, file: &str) {
        let mut w = self.world.borrow_mut();
        let kept = w.artifacts.entry(run).or_default();
        let name = format!("{ARTIFACT}{}", kept.len());
        kept.push((name, testing::zipped(FILE, file.as_bytes())));
    }

    /// Takes away job `run`'s artifacts, or every job's.
    pub(crate) fn forget_artifacts(&self, run: Option<u64>) {
        let mut w = self.world.borrow_mut();
        match run {
            Some(run) => _ = w.artifacts.remove(&run).unwrap(),
            None => w.artifacts.clear(),
        }
    }

    /// Job `run`'s artifacts are past their retention: GitHub still lists
    /// them, as expired, and serves none.
    pub(crate) fn expire_artifacts(&self, run: u64) {
        self.world.borrow_mut().expired.insert(run);
    }

    /// Job `run` ran on `runner`, not a fresh one of its own.
    pub(crate) fn ran_on(&self, run: u64, runner: &str) {
        self.world.borrow_mut().runners.insert(run, runner.into());
    }
}
