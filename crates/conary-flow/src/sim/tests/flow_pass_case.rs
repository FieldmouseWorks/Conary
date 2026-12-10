//! Exercise the real executor and runner against Hub over successive passes.
use super::{TRUNK, head};
use crate::api::Source;
use crate::attest::testing;
use crate::flow::{self, *};
use crate::sim::FRESH;
use crate::sim::Hub;
use serde_json::json;
use std::cell::RefCell;
use std::path::{Path, PathBuf};

#[path = "../../../../conary-core/tests/support/nested_cargo.rs"]
mod nested_cargo;

pub(super) const REPO: &str = "conary-test/flow-simulation";
pub(super) struct Deferred(pub(super) RefCell<Vec<PathBuf>>);
impl flow::jobs::Launch for Deferred {
    fn launch(
        &self,
        path: &Path,
    ) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let invocation = flow::jobs::invocation(path)?;
        if let conary_core::plugin::Task::Fix { pr, head, .. }
        | conary_core::plugin::Task::Judge { pr, head, .. } = invocation.task
        {
            let loc = crate::events::store::jobs::JobLoc::from_path(path).expect("db job path");
            let record = flow::Data::read(&loc.data, &loc.repo.parse().unwrap(), pr)?;
            assert_eq!(
                record.memory.head, head,
                "worker must see the Memory from this decision"
            );
        }
        self.0.borrow_mut().push(path.into());
        Ok(())
    }
}
pub(super) fn example() -> PathBuf {
    static EXECUTABLE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    EXECUTABLE
        .get_or_init(|| {
            const FIXTURE: &str = "plugin";
            // The example from its own package, so without this one's
            // dependencies. Cargo's intermediate layout is private: its
            // artifact messages locate the build.
            let output = nested_cargo::cargo()
                .args([
                    "build",
                    "--locked",
                    "-p",
                    "conary-plugin",
                    "--example",
                    FIXTURE,
                    "--message-format=json",
                ])
                .output()
                .expect("Cargo must build the shared example fixture");
            assert!(
                output.status.success(),
                "fixture build failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|message| {
                    message["reason"] == "compiler-artifact" && message["target"]["name"] == FIXTURE
                })
                .find_map(|message| message["executable"].as_str().map(PathBuf::from))
                .expect("Cargo must report the shared example executable")
        })
        .clone()
}

pub(super) struct Case {
    pub(super) hub: Hub,
    pub(super) store: RefCell<conary_core::Store>,
    _ledger: tempfile::TempDir,
    pub(super) dir: tempfile::TempDir,
    pub(super) config: flow::Config,
    pub(super) policy: conary_core::Policy,
    pub(super) deferred: Deferred,
    /// The checks the machine trusts the test producer for, as
    /// [`Case::produce`] posts them.
    trusted: std::collections::BTreeSet<String>,
}
impl Case {
    pub(super) fn new() -> Self {
        let hub = Hub::new(REPO, TRUNK);
        hub.pr(REPO, 3, &head(3));
        hub.edit_pull(REPO, 3, |p| {
            crate::sim::as_account(&mut p["user"], "owner");
            p["created_at"] = json!("2099-01-01T00:00:00Z");
        });
        hub.ci(&head(3), &[("check", "success")]);
        hub.flow_snapshot(
            REPO,
            3,
            Snapshot {
                revision: Revision::from(&hub.pull(REPO, 3).unwrap()),
                default_branch: None,
                draft: false,
                complete: true,
                rest_reviews_comments_fallback: false,
                merge_state: "CLEAN".into(),
                diff: None,
                open_threads: 0,
                threads: Default::default(),
                resolved_reviews: Default::default(),
                updated_at: 0,
                suites: Default::default(),
                rebase_removed: vec![],
                timeline_cut_at: None,
                since: Default::default(),
            },
        );
        let mut config = flow::Config {
            trusted_authors: [crate::sim::account("owner")].into(),
            settings: crate::sim::settings(),
            ..Default::default()
        };
        config
            .settings
            .people
            .insert(crate::sim::account("maintainer"));
        config.settings.settle_delay = 0;
        config.settings.handoff_after = 0;
        config.plugins.fix = Some(example());
        config.evidence = Some(Evidence {
            signer: testing::SIGNER.into(),
            fresh: Some(FRESH.into()),
            require: vec!["check".into()],
            negative: "negative".into(),
            producers: None,
        });
        config.settings.judge_key = Some(SealKey::from_hex(&"a".repeat(64)).unwrap());
        config
            .settings
            .verdict_authors
            .insert(crate::sim::account("producer"));
        let ledger = tempfile::tempdir().unwrap();
        let store = conary_core::Store::open(
            conary_core::log::Lock::take(ledger.path()).unwrap(),
            ed25519_dalek::SigningKey::from_bytes(&[5; 32]),
            None,
        )
        .unwrap();
        let case = Self {
            store: RefCell::new(store),
            _ledger: ledger,
            hub,
            dir: tempfile::tempdir().unwrap(),
            config,
            policy: conary_core::Policy::parse(b"{}").unwrap(),
            deferred: Deferred(RefCell::new(vec![])),
            trusted: Default::default(),
        };
        case.good_ci(&head(3));
        case
    }
    /// The proof `name`'s producer answering on `sha` ([`Hub::produce`]),
    /// for the check as the machine defines it now, and trusted by the
    /// machine for that check.
    pub(super) fn produce(&mut self, sha: &str, name: &str, conclusion: Option<&str>) {
        self.trust(name);
        let definition = self.config.settings.recipe(name).map(recipe_digest);
        self.hub.produce(REPO, sha, name, definition, conclusion);
    }
    /// The machine trusts the test producer for check `name` too.
    pub(super) fn trust(&mut self, name: &str) {
        self.trusted.insert(name.into());
        let trusted: Vec<_> = self.trusted.iter().map(String::as_str).collect();
        self.config.settings.producers = ProducerKeys::Read(testing::producers(&trusted));
    }
    pub(super) fn pass(&self, now: u64, dry: bool) -> Vec<flow::Report> {
        if !dry {
            return self.try_pass(now).unwrap();
        }
        let store = self.store.borrow();
        let pass = Pass {
            config: &self.config,
            policy: &self.policy,
            root: self.dir.path(),
            launcher: &self.deferred,
            now,
            dry_run: true,
            ledger: Some(store.ledger()),
        };
        pass.run(&self.hub, &REPO.parse().unwrap(), None, None)
            .unwrap()
    }
    /// A real pass, as it ended: through an API of its own, which has met
    /// no limit yet.
    pub(super) fn try_pass(&self, now: u64) -> flow::persist::Result<Vec<flow::Report>> {
        self.hub.new_pass();
        let mut store = self.store.borrow_mut();
        let pass = Pass {
            config: &self.config,
            policy: &self.policy,
            root: self.dir.path(),
            launcher: &self.deferred,
            now,
            dry_run: false,
            ledger: None,
        };
        pass.run(&self.hub, &REPO.parse().unwrap(), None, Some(&mut store))
    }
    pub(super) fn run_worker(&self) {
        for path in self.deferred.0.borrow_mut().drain(..) {
            flow::jobs::worker(&path).unwrap();
            let invocation = flow::jobs::invocation(&path).unwrap();
            let answer = flow::jobs::test_db::read_answer(&path);
            match (&invocation.task, &answer.result) {
                (
                    conary_core::plugin::Task::Fix { .. },
                    Some(Ok(conary_core::plugin::Response {
                        answer:
                            conary_core::plugin::Answer::Fix {
                                result: conary_core::plugin::FixResult::Pushed { head },
                                ..
                            },
                        ..
                    })),
                ) => {
                    self.hub.push(REPO, 3, head);
                    self.hub.refresh_flow(REPO, 3);
                    self.good_ci(head);
                }
                // The producer seals what the judge was asked on, at the
                // next generation.
                (
                    conary_core::plugin::Task::Judge { why, context, .. },
                    Some(Ok(conary_core::plugin::Response {
                        answer: conary_core::plugin::Answer::Judge { .. },
                        ..
                    })),
                ) => self.judgment_on(
                    self.hub.comments(REPO, 3).unwrap().len() as u64 + 1,
                    Judgment::Pass,
                    true,
                    crate::flow::Basis {
                        why: why.clone(),
                        context: context.clone(),
                    },
                ),
                _ => {}
            }
        }
    }
    /// Answers each launched preparation, of PR `only` or of every PR, as
    /// ready, needing a proof slot or not. Other launches stay launched.
    pub(super) fn prepared(&self, slot: bool, only: Option<u64>) {
        self.deferred.0.borrow_mut().retain(|path| {
            let invocation = flow::jobs::invocation(path).unwrap();
            let conary_core::plugin::Task::Prepare { .. } = invocation.task else {
                return true;
            };
            let name = path.file_name().unwrap().to_string_lossy();
            if only.is_some_and(|n| !name.starts_with(&format!("{n}-"))) {
                return true;
            }
            let completion = flow::jobs::Completion {
                at: flow::jobs::now(),
                waited: 0,
                result: Some(Ok(conary_core::plugin::Response {
                    contract: conary_core::plugin::CONTRACT.into(),
                    by: conary_core::plugin::Identity {
                        engine: "fixture".into(),
                        session: None,
                    },
                    execution: None,
                    answer: conary_core::plugin::Answer::Prepare {
                        ready: true,
                        slot,
                        why: "inputs built".into(),
                    },
                })),
            };
            flow::jobs::test_db::write_answer(path, &completion);
            false
        });
    }
    pub(super) fn record(&self) -> flow::Record {
        Data::read(self.dir.path(), &REPO.parse().unwrap(), 3).unwrap()
    }
    pub(super) fn approve(&self) {
        let revision = Revision::from(&self.hub.pull(REPO, 3).unwrap());
        self.hub.person_review(
            REPO,
            3,
            "maintainer",
            "User",
            &revision.head,
            &owner_approval(&REPO.parse().unwrap(), 3, &revision),
            "APPROVED",
        );
    }
    /// The connector's clean review of head 3.
    pub(super) fn clean_review(&self) {
        self.clean_review_at(0);
    }
    /// [`Self::clean_review`], its review finished at `at`.
    pub(super) fn clean_review_at(&self, at: u64) {
        self.hub.flow_review(REPO, 3, Verdict::Clean, at);
    }
    /// The body of the connector's last summary comment on PR `pr`.
    pub(super) fn connector_summary(&self, pr: u64) -> String {
        self.hub
            .comments(REPO, pr)
            .unwrap()
            .into_iter()
            .rev()
            .find(|c| {
                c.user
                    .as_ref()
                    .is_some_and(|u| u.login == crate::sim::CONNECTOR)
            })
            .and_then(|c| c.body)
            .expect("the connector's summary comment")
    }
    /// The connector's review of the PR's current head at `at`, finding
    /// `findings`, each on a thread of its own as the connector opens them.
    /// Returns the threads' ids, in order.
    pub(super) fn connector_findings(
        &self,
        findings: &[conary_core::plugin::Finding],
        at: u64,
    ) -> Vec<String> {
        self.hub.flow_review(REPO, 3, Verdict::Findings, at);
        let id = self.hub.reviews(REPO, 3).unwrap().len();
        findings
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let thread = format!("PRRT_{id}_{i}");
                let p = format!("{:?}", f.severity);
                let body = format!(
                    "**<sub><sub>![{p} Badge](https://img.shields.io/badge/{p}-yellow?style=flat)</sub></sub>  {}**\n\n{}\n\nUseful? React with 👍 / 👎.\n\n<!-- codex-code-review-finding:v1 -->",
                    f.text, f.text
                );
                self.hub.flow_thread_at(
                    REPO,
                    3,
                    &thread,
                    (&f.path, f.line),
                    (crate::sim::CONNECTOR, &body),
                );
                // Opened in that review, as GitHub links a thread's first
                // comment to it.
                self.hub.edit_flow(REPO, 3, |s| {
                    s.threads.get_mut(&thread).unwrap().review = Some(id as u64);
                });
                thread
            })
            .collect()
    }
    pub(super) fn sign_check(&self, head: &str, name: &str, receipt: Option<&[u8]>) -> u64 {
        let id = self.hub.run_id();
        self.hub.add_check(
            head,
            json!({"id":id,"name":name,"status":"completed",
            "conclusion":"success","started_at":"2026-11-01T00:00:00Z",
            "app":{"slug":"github-actions"}}),
        );
        self.attest_run(head, id, receipt);
        id
    }
    pub(super) fn attest_run(&self, head: &str, id: u64, receipt: Option<&[u8]>) {
        let tree = crate::branches::Branches::tree(&self.hub, REPO, head).unwrap();
        let mut statement = testing::statement(head, &tree, "pass");
        if let Some(receipt) = receipt {
            let mut predicate: serde_json::Value =
                serde_json::from_str(statement.lines().nth(2).unwrap()).unwrap();
            predicate["log"]["sha256"] = json!(receipt_digest(receipt));
            statement = format!("conary commit v1\n{head}\n{predicate}\n");
        }
        let claims = testing::claims(REPO, head, id, &statement);
        self.hub
            .attest(id, &testing::file(&statement, &testing::token(&claims)));
    }
    pub(super) fn negative(&self, head: &str, result: &str) -> u64 {
        self.negative_from(TRUNK, head, result)
    }
    /// [`Self::negative`], for `head` against the base branch at `tip`.
    pub(super) fn negative_from(&self, tip: &str, head: &str, result: &str) -> u64 {
        let id = self.hub.run_id();
        self.hub.add_check(
            head,
            json!({"id":id,"name":"negative","status":"completed",
            "conclusion":if result=="pass" {"failure"} else {"success"}}),
        );
        let base = crate::api::Source::merge_base(&self.hub, REPO, tip, head).unwrap();
        let statement = testing::negative_statement(&base, head, result);
        let claims = testing::claims(REPO, head, id, &statement);
        self.hub
            .attest(id, &testing::file(&statement, &testing::token(&claims)));
        id
    }
    pub(super) fn good_ci(&self, head: &str) {
        self.good_ci_from(TRUNK, head);
    }
    /// [`Self::good_ci`], for `head` against the base branch at `tip`.
    pub(super) fn good_ci_from(&self, tip: &str, head: &str) {
        self.hub.ci(head, &[("check", "success")]);
        for run in self.hub.checks_on(head) {
            // Hub's generic convenience method signs for its default repo;
            // this fixture uses the example's reserved simulation namespace.
            self.hub.forget_artifacts(Some(run.id));
            self.attest_run(head, run.id, None);
        }
        self.negative_from(tip, head, "none");
    }
    /// A producer's judgment, judged for every reason on what GitHub shows
    /// now with no worker answers. Returns what it was judged on.
    pub(super) fn judgment(
        &self,
        generation: u64,
        verdict: Judgment,
        attest: bool,
    ) -> crate::flow::Basis {
        let basis = super::judged_for_everything(&self.hub, REPO);
        self.judgment_on(generation, verdict, attest, basis.clone());
        basis
    }
    /// A producer's v3 judgment of the PR's current revision, judged on
    /// `basis`, and its signed receipt when `attest`.
    pub(super) fn judgment_on(
        &self,
        generation: u64,
        verdict: Judgment,
        attest: bool,
        basis: crate::flow::Basis,
    ) {
        let revision = Revision::from(&self.hub.pull(REPO, 3).unwrap());
        let provenance = super::judge_provenance();
        let body = self
            .config
            .settings
            .judge_key
            .as_ref()
            .unwrap()
            .judgment_by(
                REPO,
                3,
                verdict,
                &revision,
                generation,
                provenance.clone(),
                basis.clone(),
            )
            .unwrap();
        self.hub.flow_comment(REPO, 3, "producer", &body);
        if attest {
            self.sign_check(
                &revision.head,
                "conary/judgment",
                Some(&judgment_receipt_by(
                    &revision,
                    generation,
                    Some(verdict),
                    Some(&provenance),
                    Some(&basis),
                )),
            );
        }
    }
    /// A minor Renovate update with Renovate's automerge on, its review
    /// clean and CI green: settled, in a repository with no train.
    pub(super) fn renovate() -> Self {
        let mut c = Self::new();
        c.config.settings.renovate_email = Some("bot@renovateapp.com".into());
        c.config.settings.renovate_login = Some(crate::sim::account("renovate[bot]"));
        c.hub.edit_pull(REPO, 3, |p| {
            p["head"]["ref"] = json!("renovate/foo");
            p["title"] = json!("Update foo from 1.4 to 1.5");
            p["body"] = json!("🚦 **Automerge**: Enabled.");
        });
        c.hub.refresh_flow(REPO, 3);
        c.hub.commit_details(
            &head(3),
            Some("deps: bump"),
            Some("bot@renovateapp.com"),
            Some("bot@renovateapp.com"),
        );
        c.clean_review();
        c
    }
    pub(super) fn as_bot(&mut self) {
        self.hub
            .edit_pull(REPO, 3, |p| p["head"]["ref"] = json!("renovate/dep"));
        self.hub.commit_details(
            &head(3),
            Some("change: bot"),
            Some("bot@example.org"),
            Some("bot@example.org"),
        );
        self.config.settings.renovate_email = Some("bot@example.org".into());
        self.config
            .settings
            .bot_emails
            .insert("bot@example.org".into());
        self.hub.refresh_flow(REPO, 3);
    }
}
