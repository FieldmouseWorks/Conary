//! Permission is based on independently attested producer records, never
//! controller-posted assertions. Plugins remain a work protocol. The
//! reviewer's word is a gate, not evidence (burrow's `docs/CANON.md`), so nothing here
//! asks for it: the flow's decision waits for it, and `scope::current`
//! refuses permission when it changed since.
use super::persist::Result;
use super::*;
use crate::attest::{Signer, Subject, Trust, attested, skipped};
use conary_core::op::Outcome;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Whose attestations count as evidence, from the machine's configuration.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    /// The CI workflow whose attestations count, as `OWNER/REPO/PATH`.
    #[schemars(extend("x-spender" = false))]
    pub signer: String,
    /// The prefix of runners started for one job, whose results count beside
    /// GitHub-hosted ones. `null` accepts GitHub-hosted jobs only.
    #[schemars(extend("x-spender" = false))]
    pub fresh: Option<String>,
    /// The checks whose attested results a landing needs, on the tree that
    /// lands: the head's, for a PR that lands itself, and the candidate's,
    /// as the train's gate asks them, for one that lands through the train.
    #[schemars(extend("x-spender" = false))]
    pub require: Vec<String>,
    /// The check whose attested negative run a new test needs.
    #[schemars(extend("x-spender" = false))]
    pub negative: String,
    /// The machine's producer keys file (`docs/ci-attestation.md`, service producer attestations):
    /// the services whose signed results count, read each time the
    /// configuration loads. None trusts no service. One named that doesn't
    /// read stops only what needs a producer's word: such a PR waits on why
    /// ([`unread_keys`]), and the landing gate and the train's step refuse.
    #[serde(default)]
    #[schemars(extend("x-spender" = false))]
    pub producers: Option<std::path::PathBuf>,
}
impl Evidence {
    /// Whose attestations count: the CI signer this names, and `producers`,
    /// the keys its `producers` file held when the configuration loaded
    /// ([`Settings::producers`]), so the landing gate and the CI reader
    /// trust the same ones. Keys that didn't read fail closed.
    pub(crate) fn trust(&self, producers: &super::ProducerKeys) -> Result<Trust> {
        Ok(Trust {
            signer: self.signer.parse::<Signer>()?,
            fresh: self.fresh.clone(),
            producers: producers
                .keys()
                .map_err(|why| format!("producer keys don't read: {why}"))?
                .clone(),
        })
    }
    /// Whose attestations count for what only CI's attestation can prove,
    /// a deferred check ([`super::deferred`]): the CI signer, and no
    /// producer, as no service statement is counted there. So a producer
    /// keys file that doesn't read keeps nothing of it from being read.
    pub(crate) fn ci_trust(&self) -> Result<Trust> {
        Ok(Trust {
            signer: self.signer.parse::<Signer>()?,
            fresh: self.fresh.clone(),
            producers: Default::default(),
        })
    }
    pub(crate) fn negatives(
        &self,
        producers: &super::ProducerKeys,
    ) -> Result<crate::train::Negatives> {
        self.negatives_under(self.trust(producers)?)
    }
    fn negatives_under(&self, trust: Trust) -> Result<crate::train::Negatives> {
        if self.negative.trim().is_empty() {
            return Err("negative check is not configured".into());
        }
        Ok(crate::train::Negatives {
            check: self.negative.clone(),
            trust,
        })
    }
}
/// What a PR whose decision needs a producer's word waits on when the
/// machine's producer keys don't read: its proofs' state (`settings.proofs`)
/// or its required evidence (`evidence.require`) can't be told, so it's
/// none of them, never a pending proof to start. Named for the first check
/// that needs them, with why the keys don't read. A PR that needs none, or
/// keys that read, waits on nothing here.
pub(super) fn unread_keys(f: &Facts, evidence: Option<&Evidence>) -> Option<super::Degradation> {
    let why = f.settings.producers.keys().err()?;
    let check = f
        .settings
        .proofs
        .keys()
        .chain(evidence.into_iter().flat_map(|e| &e.require))
        .next()?;
    Some(super::Degradation::new(
        super::Degraded::Lookup {
            check: check.clone(),
        },
        format!("producer keys don't read: {why}"),
    ))
}
pub fn judgment_receipt(
    revision: &Revision,
    generation: u64,
    verdict: Option<Judgment>,
) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({"kind":"judgment","revision":revision,
        "generation":generation,"verdict":verdict}))
    .expect("receipt")
}
/// A judgment's receipt: the legacy one, plus the issuance's provenance when
/// it has one and, for a v3 issuance, the `why` and `context` it was judged
/// under, so its signed log binds exactly what the sealed issuance says.
pub fn judgment_receipt_by(
    revision: &Revision,
    generation: u64,
    verdict: Option<Judgment>,
    provenance: Option<&conary_core::plugin::Provenance>,
    basis: Option<&Basis>,
) -> Vec<u8> {
    let mut receipt = serde_json::json!({"kind":"judgment","revision":revision,
        "generation":generation,"verdict":verdict});
    let fields = receipt.as_object_mut().expect("a receipt is an object");
    if let Some(provenance) = provenance {
        fields.insert("provenance".into(), serde_json::json!(provenance));
    }
    if let Some(basis) = basis {
        fields.insert("why".into(), serde_json::json!(basis.why));
        fields.insert("context".into(), serde_json::json!(basis.context));
    }
    serde_json::to_vec(&receipt).expect("receipt")
}
pub fn major_receipt(revision: &Revision, generation: u64, verdict: Option<Major>) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({"kind":"major","revision":revision,
        "generation":generation,"verdict":verdict}))
    .expect("receipt")
}
/// A proof's definition, as a service's statement names it
/// (`docs/ci-attestation.md`, service producer attestations): the SHA-256 of its recipe's JSON.
pub fn recipe_digest(recipe: &Recipe) -> String {
    receipt_digest(&serde_json::to_vec(recipe).expect("a recipe is JSON"))
}
pub fn receipt_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A lookup of a check's attested result that couldn't tell whether it
/// holds: GitHub didn't answer a read it needed. It's a degraded path
/// ([`super::degraded`]), never a pass.
#[derive(Debug)]
pub(crate) struct CantTell(pub super::Degradation);
impl std::fmt::Display for CantTell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Degraded: {}", self.0)
    }
}
impl std::error::Error for CantTell {}
/// A read every check shares that GitHub didn't answer, or that stopped
/// short: none of them can tell.
fn cant(read: super::Reading, why: String) -> super::persist::Error {
    Box::new(CantTell(super::Degradation {
        what: super::Degraded::Read { read },
        why,
        since: None,
    }))
}
/// A read `check` needed that GitHub didn't answer is a lookup that
/// couldn't tell; any other error is the lookup's own answer.
fn told<T>(check: &str, read: Result<T>) -> Result<T> {
    read.map_err(|e| {
        if e.is::<crate::ApiError>() {
            Box::new(CantTell(super::Degradation {
                what: super::Degraded::Lookup {
                    check: check.to_owned(),
                },
                why: super::degraded::why(&*e),
                since: None,
            })) as super::persist::Error
        } else {
            e
        }
    })
}
/// What the deferred checks' shared reads count as, when they can't tell.
const DEFERRED: &str = "deferred checks";
/// A deferred lookup's answer, `check` recorded as looked at unless GitHub
/// didn't answer a read it needed ([`told`]).
fn deferred_lookup<T>(
    check: &str,
    read: Result<T>,
    looked: &mut std::collections::BTreeSet<super::Degraded>,
) -> Result<T> {
    let answer = told(check, read);
    if !answer.as_ref().is_err_and(|e| e.is::<CantTell>()) {
        looked.insert(super::Degraded::Lookup {
            check: check.to_owned(),
        });
    }
    answer
}
/// Whether every attested result a landing needs holds. Each lookup or
/// shared read that told yes or no, rather than couldn't tell, goes in
/// `looked`.
/// Whether `grant` puts the head in the merge train, rather than landing
/// it: a train PR's join, or its seated wait. The train lands only a
/// candidate whose own gate passed `evidence.require` attested, on the tree
/// that lands (`train::step`), so its head isn't asked them: a repo's gate
/// may run only on the candidate. A merge or settlement lands the head
/// itself and is always asked them, on the head.
fn joins_train(grant: &Step, f: &Facts) -> bool {
    super::decide::by_train(f) && matches!(grant, Step::JoinTrain | Step::Wait { .. })
}

/// Whether the facts permit `grant`, one of the steps `pass::grants` names.
pub(crate) fn authorize<G: Write>(
    pass: &Pass<'_>,
    github: &G,
    f: &Facts,
    grant: &Step,
    looked: &mut std::collections::BTreeSet<super::Degraded>,
) -> Result<()> {
    if super::approval::required(f) && !super::approval::approved(pass, github, f)? {
        return Err("An authorized person's scoped approval is required".into());
    }
    if f.classified.class == conary_core::Class::R2
        && !super::approval::required(f)
        && f.judgment_generation.is_none()
    {
        return Err("R2 landing requires an attested passing judgment".into());
    }
    let evidence = pass
        .config
        .evidence
        .as_ref()
        .ok_or("producer attestation verifier is not configured")?;
    if evidence.require.is_empty() {
        return Err("no required attested gate is configured".into());
    }
    let repo = f.repo.to_string();
    let receipts: std::collections::BTreeSet<String> =
        ["conary/judgment".into(), "conary/major".into()].into();
    if evidence
        .require
        .iter()
        .any(|name| receipts.contains(name) || name == &evidence.negative)
    {
        return Err("required gate collides with producer receipt or negative evidence".into());
    }
    if f.settings
        .proofs
        .keys()
        .any(|name| receipts.contains(name) || name == &evidence.negative)
    {
        return Err("proof check name collides with producer receipt or negative evidence".into());
    }
    let trust = evidence.trust(&f.settings.producers)?;
    // Every check on the head must be green (`observations` holds that), but
    // producer attestation is asked only of what the machine names as
    // evidence: its required checks (unless the train asks them of its
    // candidate instead) and, unless the PR is docs-only, its proofs. Any
    // other green check is a PR job's, whose token names GitHub's merge
    // commit rather than the head, and a status can't attest.
    // A deferred check is proven only by its own owned dispatch's record.
    let proofs = deferred_lookup(
        DEFERRED,
        super::deferred::verify(github, f, pass.now, &|p| {
            deferred(github, f, &trust, p).map(|r| r.is_ok())
        }),
        looked,
    )?;
    let effective = observations(github, f, &f.revision.head, Some(evidence))?;
    looked.insert(super::Degraded::Read {
        read: super::Reading::Observations,
    });
    let mut required = std::collections::BTreeSet::new();
    if !joins_train(grant, f) {
        required.extend(evidence.require.iter().cloned());
    }
    if !effective.docs {
        // Every effective spelling of a proof, since `check` reads runs by
        // exact name and GitHub's check names ignore case.
        for name in f.settings.proofs.keys() {
            let spellings: Vec<_> = effective
                .runs
                .iter()
                .filter(|r| r.name.eq_ignore_ascii_case(name))
                .map(|r| r.name.clone())
                .collect();
            if spellings.is_empty() {
                required.insert(name.clone());
            }
            required.extend(spellings);
        }
    }
    // A deferred check is proven by its own owned record below, never by the
    // newest run of its name.
    required.retain(|name| !f.settings.deferred.checks.contains_key(name));
    for proof in &proofs {
        deferred_lookup(
            &proof.name,
            deferred(github, f, &trust, proof).map_err(Into::into),
            looked,
        )?
        .map_err(|why| -> super::persist::Error { why.into() })?;
    }
    for name in required {
        check(github, f, &trust, &f.revision.head, &name, None, looked)?;
    }
    if !(f.red_fix && !f.base_held) {
        let negatives = evidence.negatives_under(trust.clone())?;
        let negative = &evidence.negative;
        let base = told(
            negative,
            github
                .merge_base(
                    &repo,
                    f.base_tip.as_deref().ok_or("negative base unknown")?,
                    &f.revision.head,
                )
                .map_err(Into::into),
        )?;
        let verdict = told(
            negative,
            crate::train::verify_negative(
                github,
                github,
                &f.repo,
                &base,
                &f.revision.head,
                &negatives,
            )
            .map_err(Into::into),
        )?;
        looked.insert(super::Degraded::Lookup {
            check: negative.clone(),
        });
        verdict.map_err(|why| format!("negative evidence: {why}"))?;
    }

    let records = github
        .reviews(&repo, f.number)
        .map_err(|e| cant(super::Reading::Reviews, super::degraded::why(&e)))?;
    looked.insert(super::Degraded::Read {
        read: super::Reading::Reviews,
    });
    if super::reviews::changes_requested(&records) {
        return Err("Review changes were requested before permission was used".into());
    }
    if let Some(generation) = f.judgment_generation {
        // A conflict or unsupported tombstone cannot be made positive by a local result.
        if f.judgment.is_none() {
            return Err("judgment issuance is a tombstone".into());
        }
        check(
            github,
            f,
            &trust,
            &f.revision.head,
            "conary/judgment",
            Some(&judgment_receipt_by(
                &f.revision,
                generation,
                f.judgment.as_ref().map(|j| j.verdict),
                f.judgment.as_ref().and_then(|j| j.provenance.as_ref()),
                f.judgment.as_ref().and_then(|j| j.basis.as_ref()),
            )),
            looked,
        )?;
    } else if let Some(carried) = &f.carried {
        // A carried judgment's evidence is its own receipt, on the head it
        // judged: that head's runs, not the head now's.
        let j = &carried.judged;
        let head = &j.revision.head;
        let name = "conary/judgment";
        let receipt = judgment_receipt_by(
            &j.revision,
            carried.generation,
            Some(j.verdict),
            j.provenance.as_ref(),
            j.basis.as_ref(),
        );
        let answer = told(name, github.check_runs(&repo, head).map_err(Into::into))
            .and_then(|runs| verify(github, f, &trust, head, name, runs, Some(&receipt)));
        seen(name, answer, looked)?;
    }
    if let Some(generation) = f.major_generation {
        if f.major.is_none() {
            return Err("dependency issuance is a tombstone".into());
        }
        check(
            github,
            f,
            &trust,
            &f.revision.head,
            "conary/major",
            Some(&major_receipt(&f.revision, generation, f.major)),
            looked,
        )?;
    }
    Ok(())
}
/// One deferred check's evidence: the check run of the owned dispatch's own
/// workflow run, attested for this head, tree and dispatch id.
pub(crate) fn deferred<G: Write>(
    github: &G,
    f: &Facts,
    trust: &Trust,
    proof: &super::deferred::Proof,
) -> std::result::Result<std::result::Result<(), String>, crate::api::ApiError> {
    let repo = f.repo.to_string();
    let head = &f.revision.head;
    let name = &proof.name;
    let run = github
        .check_runs(&repo, &proof.sha)?
        .into_iter()
        .find(|c| c.id == proof.check_run);
    let Some(run) = run else {
        return Ok(Err(format!("{name}: its check run is gone")));
    };
    if run.name != *name
        || run.status != "completed"
        || run.conclusion.as_deref() != Some("success")
    {
        return Ok(Err(format!("{name}: producer check is not successful")));
    }
    if github.job(&repo, run.id)?.map(|j| j.run_id) != Some(proof.run) {
        return Ok(Err(format!(
            "{name}: its check run is not the owned dispatch's job"
        )));
    }
    let tree = github.tree(&repo, head)?;
    let verified = attested(
        github,
        github,
        &f.repo,
        Subject::Deferred {
            commit: head,
            tree: &tree,
            dispatch_id: &proof.dispatch_id,
        },
        &run,
        trust,
    )?;
    let verified = match verified {
        Ok(verified) => verified,
        Err(why) => return Ok(Err(format!("{name}: {why}"))),
    };
    if verified.result != Outcome::Pass {
        return Ok(Err(format!("{name}: producer did not pass")));
    }
    Ok(Ok(()))
}

fn check<G: Write>(
    github: &G,
    f: &Facts,
    trust: &Trust,
    head: &str,
    name: &str,
    receipt: Option<&[u8]>,
    looked: &mut std::collections::BTreeSet<super::Degraded>,
) -> Result<()> {
    let answer = told(name, observations(github, f, head, None))
        .and_then(|observed| verify(github, f, trust, head, name, observed.runs, receipt));
    seen(name, answer, looked)
}
/// `answer`, with `name` recorded as looked at unless GitHub didn't answer
/// a read it needed ([`told`]).
fn seen(
    name: &str,
    answer: Result<()>,
    looked: &mut std::collections::BTreeSet<super::Degraded>,
) -> Result<()> {
    if !answer.as_ref().is_err_and(|e| e.is::<CantTell>()) {
        looked.insert(super::Degraded::Lookup {
            check: name.to_owned(),
        });
    }
    answer
}
/// Whether `runs`, `head`'s, hold `name`'s attested pass for `head`'s tree,
/// its signed log binding `receipt` when there is one.
fn verify<G: Write>(
    github: &G,
    f: &Facts,
    trust: &Trust,
    head: &str,
    name: &str,
    runs: Vec<crate::api::CheckRun>,
    receipt: Option<&[u8]>,
) -> Result<()> {
    let repo = f.repo.to_string();
    let mut latest: Vec<_> = runs.into_iter().filter(|r| r.name == name).collect();
    if receipt.is_some() {
        // A receipt is one producer issuance, not a conjunction of every
        // workflow that published this role in the past.
        latest = latest
            .into_iter()
            .max_by_key(|r| r.id)
            .into_iter()
            .collect();
    }
    if latest.is_empty() {
        return Err(format!("{name}: no attested check run (statuses cannot attest)").into());
    }
    let tree = told(name, github.tree(&repo, head).map_err(Into::into))?;
    for run in latest {
        let verified = told(
            name,
            attested_pass(github, f, trust, head, &tree, &run).map_err(Into::into),
        )?
        .map_err(|why| format!("{name}: {why}"))?;
        if let Some(receipt) = receipt
            && verified.log.as_deref() != Some(receipt_digest(receipt).as_str())
        {
            return Err(
                format!("{name}: signed producer log does not bind this exact result").into(),
            );
        }
    }
    Ok(())
}

/// Whether `run`, a check run on `head` (whose tree is `tree`), is its
/// producer's attested pass of its check, as the machine defines that check
/// now, or why not: what the landing gate asks of each run of a check it
/// needs, and the one thing the CI reader asks of a required check's run
/// before it reads that check green ([`super::proved`]). Only GitHub not
/// answering is an error.
pub(super) fn attested_pass<G: Write>(
    github: &G,
    f: &Facts,
    trust: &Trust,
    head: &str,
    tree: &str,
    run: &crate::api::CheckRun,
) -> std::result::Result<std::result::Result<crate::attest::Attested, String>, crate::ApiError> {
    if run.status != "completed" || run.conclusion.as_deref() != Some("success") {
        return Ok(Err("producer check is not successful".into()));
    }
    // A proof's pass counts only for the recipe the machine selects now.
    let definition = f.settings.recipe(&run.name).map(recipe_digest);
    let verified = match attested(
        github,
        github,
        &f.repo,
        Subject::Commit {
            commit: head,
            tree,
            definition: definition.as_deref(),
        },
        run,
        trust,
    )? {
        Ok(verified) => verified,
        Err(why) => return Ok(Err(why)),
    };
    // A result counts here only whole: nothing covers what it skipped.
    match skipped(&verified.attest) {
        Err(why) => return Ok(Err(why)),
        Ok(skipped) if !skipped.is_empty() => {
            return Ok(Err(format!(
                "it skipped {}, so it says nothing about them",
                skipped.join(", ")
            )));
        }
        Ok(_) => {}
    }
    if verified.result != Outcome::Pass {
        return Ok(Err("producer did not pass".into()));
    }
    Ok(Ok(verified))
}

/// The head's checks, read again. A read of them that GitHub didn't answer
/// can't tell ([`CantTell`]); a PR that moved is the answer no.
fn observations<G: Write>(
    github: &G,
    f: &Facts,
    head: &str,
    evidence: Option<&Evidence>,
) -> Result<super::ci::Result> {
    let repo = f.repo.to_string();
    let read = super::Reading::Observations;
    let failed = |e: crate::ApiError| cant(read, super::degraded::why(&e));
    let snapshot = github.snapshot(&repo, f.number).map_err(failed)?;
    if snapshot.revision != f.revision {
        return Err("producer check scope changed".into());
    }
    let paths = github
        .files(
            &repo,
            f.base_tip.as_deref().ok_or("check base unknown")?,
            head,
        )
        .map_err(failed)?;
    let mut reads = super::Reads::default();
    let empty = std::collections::BTreeSet::new();
    let prior = if head == f.revision.head {
        &f.prior_settled
    } else {
        &empty
    };
    let observed = super::ci::checks(
        github,
        &repo,
        head,
        &f.revision.base,
        &paths,
        // The policy's word on these same paths: `read` classified the diff
        // from this base tip to this head.
        f.classified.docs,
        &snapshot.suites,
        &f.settings,
        prior,
        !super::decide::by_train(f),
        &mut reads,
    )
    .map_err(|e| cant(read, e.degradation.why))?;
    if let Some(d) = reads.met.first() {
        return Err(cant(read, d.why.clone()));
    }
    if head == f.revision.head {
        let skip_negative = (f.red_fix && !f.base_held)
            .then(|| evidence.map(|e| e.negative.trim()))
            .flatten()
            .filter(|n| !n.is_empty());
        let checks: Vec<_> = observed
            .checks
            .iter()
            .filter(|c| skip_negative.is_none_or(|n| c.name != n))
            .cloned()
            .map(|mut c| {
                if let Some((name, _)) = f.settings.proof_recipe(&c.name) {
                    c.name.clone_from(name);
                }
                c
            })
            .collect();
        if checks != f.checks || checks.iter().any(|c| c.state != Ci::Green) {
            return Err("Blocking or changed CI observations before permission".into());
        }
    }
    Ok(observed)
}
