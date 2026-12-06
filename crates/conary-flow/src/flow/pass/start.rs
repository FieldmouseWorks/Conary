//! Starting a new flow worker job: atomically persisting its `jobs` row and
//! PR record ownership in `flow.db` before spawning the worker process.
use super::super::jobs::{self, Purpose};
use super::super::persist::Result;
use super::super::*;
use super::Pass;

impl Pass<'_> {
    pub(crate) fn start(
        &self,
        facts: &Facts,
        purpose: Purpose,
        task: conary_core::plugin::Task,
        handed: Vec<Option<String>>,
        record: &mut Record,
        data: &Data,
    ) -> Result<()> {
        let kind = match purpose {
            Purpose::Fix(_) => "fix",
            Purpose::Judge => "judge",
            Purpose::Stuck(_) => "job",
            // A proof's preparation is the proof plugin's to answer.
            Purpose::Proof | Purpose::Prepare => "proof",
        };
        // Paused since its decision: nothing is saved or launched.
        super::super::pause::effect(self.root, &facts.repo, facts.number)?;
        let executable = self
            .path(kind)
            .ok_or("plugin is not configured")?
            .to_path_buf();
        let id = super::job_id(facts, record)?;
        record.sequence += 1;
        let path = data.job_path(facts.number, record.sequence);
        // A proof's deadline is sized from its own history; its
        // preparation's is `proof_timeout`.
        let sized =
            matches!(purpose, Purpose::Proof).then(|| super::super::durations::sized(facts));
        let timeout = match (&purpose, &sized) {
            (_, Some(sized)) => sized.seconds,
            (Purpose::Prepare, _) => facts.settings.proof_timeout,
            _ => facts.settings.job_timeout,
        };
        let deadline = self.now.saturating_add(timeout);
        // Waiting for a machine slot is free up to `proof_timeout` in all,
        // fixed now as its deadline is.
        let wait_cap = Some(facts.settings.proof_timeout);
        let tree = match &task {
            conary_core::plugin::Task::Prepare { tree, .. }
            | conary_core::plugin::Task::Proof { tree, .. } => Some(tree.clone()),
            _ => None,
        };
        let choice = task
            .kind()
            .and_then(|kind| self.config.execution.get(&kind))
            .cloned();
        let request_json = serde_json::to_string(&jobs::Invocation {
            executable,
            task,
            choice,
            deadline,
            response_bytes: 1_048_576,
            wait_cap,
        })?;
        let purpose_name = crate::events::store::jobs::purpose_str(&purpose);
        // Only a proof its preparation said needs no slot holds none.
        let slotless =
            matches!(purpose, Purpose::Proof) && !super::super::proofs::needs_slot(facts);
        record.jobs.push(jobs::Work {
            purpose,
            slotless,
            sized,
            wait_cap,
            job: Job {
                id,
                revision: facts.revision.clone(),
                state: JobState::Running,
                started: self.now,
                repeated: false,
            },
            path: path.clone(),
            deadline,
            posted: false,
            recipes: super::super::proofs::selected(facts),
            tree,
            handed,
            sent: Default::default(),
        });
        let new_job = crate::events::store::jobs::NewJob {
            repo: &facts.repo.canonical(),
            pr: facts.number,
            seq: record.sequence,
            purpose: purpose_name,
            state: "running",
            started_at: self.now,
            ended_at: None,
            deadline,
            wait_cap,
            waited: 0,
            waiting_since: None,
            posted: false,
            request_json: &request_json,
            answer_json: None,
            cancel_reason: None,
            log_tail: None,
            updated_at: self.now,
        };
        // Persist job row and record ownership atomically before spawning.
        // A crash in this window times out; it never starts the same fix twice.
        data.save_with_job(facts.number, record, &new_job)?;
        self.launcher.launch(&path)?;
        Ok(())
    }
}
