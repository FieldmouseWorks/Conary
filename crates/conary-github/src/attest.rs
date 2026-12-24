//! Attested evidence (`docs/CANON.md`): the verifier for CI and
//! service producer attestations.
//!
//! - CI (`docs/ci-attestation.md`): a private repo's gate result, or a PR's
//!   negative run, signed with its job's own GitHub OIDC token, whose
//!   audience names the digest of the statement it came with. It counts
//!   only once GitHub's signature, the signer workflow, the statement and
//!   the check run all agree.
//! - A service on the machine ([`service`], `docs/ci-attestation.md`, service producer attestations):
//!   a statement in its check run's output, signed with a producer key the
//!   machine's own configuration trusts for that producer and check.

use std::io::{Cursor, Read};

use serde::Deserialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use conary_core::op::{Attest, Outcome, Repo};

use crate::api::{ApiCause, ApiError, CheckRun, Source};

/// GitHub reads needed to verify CI attestations.
pub trait Verify: crate::branches::Branches + Actions {}

impl<T: crate::branches::Branches + Actions + ?Sized> Verify for T {}

/// The issuer of GitHub Actions' OIDC tokens.
pub const ISSUER: &str = "https://token.actions.githubusercontent.com";
/// Where GitHub publishes the keys it signs them with.
pub const KEYS: &str = "https://token.actions.githubusercontent.com/.well-known/jwks";
/// A token's audience: this, then its statement's SHA-256 in lowercase hex.
pub const AUDIENCE: &str = "conary-attestation:v1:sha256:";
/// The artifacts a run keeps its attestations in, each holding the one file.
pub const ARTIFACT: &str = "conary-attestation-";
pub const FILE: &str = "conary-attestation";
/// A statement and its token are a few kilobytes; a file far past that
/// isn't one, and isn't read whole.
const MOST: u64 = 64 * 1024;

/// What the machine trusts to attest a result: the CI workflows that sign
/// and the runners it counts from, and the services' producer keys. Its
/// own configuration, never a repository's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trust {
    /// The workflows whose jobs' attestations count. An empty list fails
    /// closed for CI attestations while still allowing [`Self::producers`].
    pub signers: Vec<Signer>,
    /// What the name of each self-hosted runner started fresh for one job
    /// starts with, which only the launcher of such runners gives one. With
    /// none, a CI attestation counts only from GitHub's own runners.
    pub fresh: Option<String>,
    /// The services whose signed results count, and for which checks.
    pub producers: service::Producers,
}

impl Trust {
    /// Whether an attestation the ledger kept counts now: a CI one while
    /// its token names one of the signers the machine names now, a service one
    /// while the machine still trusts its key for its producer and check.
    /// Evidence a signer the machine no longer trusts attested counts for
    /// nothing more.
    pub fn holds(&self, attest: &Attest) -> bool {
        match attest {
            Attest::GithubToken { token, .. } => signed_by(token, &self.signers),
            Attest::Service {
                statement,
                key,
                signature,
            } => service::holds(statement, key, signature, &self.producers),
        }
    }
}

/// A workflow whose jobs' attestations count, at a commit on its
/// repo's default branch (`docs/ci-attestation.md`, rule 2): a CI workflow
/// the machine trusts to sign, which it names as
/// `owner/repo/.github/workflows/file.yml`, as GitHub's `job_workflow_ref`
/// starts. A branch's copy of it, or a PR's run of the copy it changes,
/// could sign anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signer {
    pub repo: Repo,
    /// Its path in `repo`, under `.github/workflows/`.
    pub workflow: String,
}

impl std::str::FromStr for Signer {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let bad = || format!("{s:?} isn't owner/repo/.github/workflows/FILE");
        let mut parts = s.splitn(3, '/');
        let (Some(owner), Some(name), Some(workflow)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(bad());
        };
        let file = workflow
            .strip_prefix(".github/workflows/")
            .ok_or_else(bad)?;
        // GitHub runs a workflow only from that directory itself, and ends
        // its ref at the first `@`.
        if file.is_empty() || file.contains(['/', '@']) {
            return Err(bad());
        }
        Ok(Self {
            repo: format!("{owner}/{name}").parse().map_err(|_| bad())?,
            workflow: workflow.to_owned(),
        })
    }
}

impl std::fmt::Display for Signer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.repo, self.workflow)
    }
}

/// A GitHub Actions job, as GitHub records it. A job is a check run of the
/// same id.
#[derive(Debug, Clone, Deserialize)]
pub struct Job {
    pub run_id: u64,
    /// Which attempt of its run it's in.
    pub run_attempt: u64,
    /// The runner that took it, as GitHub records it: no workflow can
    /// change which one that was.
    #[serde(default)]
    pub runner_name: Option<String>,
}

/// One of a run's artifacts, as GitHub lists them.
#[derive(Debug, Clone, Deserialize)]
pub struct Artifact {
    pub id: u64,
    pub name: String,
    pub expired: bool,
}

/// One of the keys GitHub publishes (a JWK).
#[derive(Debug, Clone, Deserialize)]
pub struct Key {
    pub kid: String,
    pub kty: String,
    /// An RSA key's modulus and exponent, base64url.
    #[serde(default)]
    pub n: String,
    #[serde(default)]
    pub e: String,
}

/// What checking an attestation reads from GitHub Actions.
pub trait Actions {
    /// A job: `None` for a check run that's no job.
    fn job(&self, repo: &str, job: u64) -> Result<Option<Job>, ApiError>;
    /// A run's artifacts.
    fn artifacts(&self, repo: &str, run: u64) -> Result<Vec<Artifact>, ApiError>;
    /// An artifact, as GitHub's zip of it.
    fn artifact(&self, repo: &str, id: u64) -> Result<Vec<u8>, ApiError>;
    /// The keys GitHub signs its OIDC tokens with, as it publishes them: kept
    /// a while where GitHub says they may be, never past that, so not
    /// asked again for every token checked.
    fn keys(&self) -> Result<Vec<Key>, ApiError>;
    /// [`Self::keys`] as GitHub publishes them this moment, asked afresh
    /// even where they're kept: asked when a token names a key the kept ones
    /// don't have, as a token signed with a key GitHub has just rotated to
    /// does. Where nothing keeps them, they're [`Self::keys`].
    fn fresh_keys(&self) -> Result<Vec<Key>, ApiError> {
        self.keys()
    }
}

/// What an attestation is asked to be about: what its statement has to say,
/// and which of its token's claims are held to it.
#[derive(Debug, Clone, Copy)]
pub enum Subject<'a> {
    /// A check passing on `commit`, whose tree is `tree`: a push's gate,
    /// or a PR head's proof. `definition` is the SHA-256 of the check's
    /// definition as the machine configures it (a flow proof's recipe), or
    /// `None` where it configures none. Only a service statement can sign
    /// one, so a check the machine defines counts only from a service.
    Commit {
        commit: &'a str,
        tree: &'a str,
        definition: Option<&'a str>,
    },
    /// A PR revision's negative run, its new tests on its base's code
    /// (`docs/ci-attestation.md`, "Negative runs"): `head` on its merge
    /// base `base`.
    Negative { base: &'a str, head: &'a str },
    /// A deferred check's gate, run by a dispatched workflow for the
    /// dispatch `dispatch_id`, on `commit` (whose tree is `tree`). A dispatch runs
    /// on the ref it was sent to, so its token's `sha` is not the commit; the
    /// signed statement names the commit and the dispatch id instead, and the token
    /// still has to be this check run's own job's.
    Deferred {
        commit: &'a str,
        tree: &'a str,
        dispatch_id: &'a str,
    },
    /// A PR revision's gate passing on exactly `tree`, for `head` on its
    /// merge base `base` (`conary revision v1`). Only CI's own attestation
    /// says it, never a service's.
    Revision {
        base: &'a str,
        head: &'a str,
        tree: &'a str,
    },
}

/// An attestation that holds, as it was checked, and the result it attests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attested {
    pub attest: Attest,
    /// A gate's pass, or what a negative run's new tests did on the old
    /// code: failed, passed, had nothing to run, or couldn't tell (`Error`).
    pub result: Outcome,
    /// The SHA-256 of the run's log its producer signed, when it signed one:
    /// what binds a review's or a judgment's exact receipt.
    pub log: Option<String>,
    /// Why a gate or negative run could not judge the change, when `result` is
    /// [`Outcome::Error`].
    pub error: Option<String>,
}

/// The attestation of `run`'s result on `subject`, by a producer `trust`
/// trusts, checked, or why none counts. Only GitHub not answering is an
/// error. A check run whose output carries a service statement counts by
/// that statement alone ([`service`]); any other, by its job's CI
/// attestation, signed by `trust`'s signer's jobs. A self-hosted runner
/// counts as started fresh for its job only with a name that starts with
/// `trust.fresh`, which only the launcher of such runners gives one; with
/// none, only GitHub's hosted runners count. A commit's CI result that
/// skipped some checks counts for the ones it ran: its caller asks
/// [`skipped`] which, and decides what covers the rest.
/// Whether `run` may be a required check's word on `commit` of `repo`: a
/// GitHub Actions job, which only CI's attestation proves, or a run whose
/// service statement holds for it by a producer `producers` trust (none
/// when the machine's keys don't read). Any other run of a required name,
/// another App's unsigned one, is no word on it, as a status is none: it
/// neither passes, fails nor runs the check. That a run may be the check's
/// word isn't that its pass counts: a job's pass counts only by its
/// attestation ([`attested`]), which the flow's CI reader asks of a
/// required check's run before it reads it green.
pub fn may_attest(
    run: &CheckRun,
    producers: Option<&service::Producers>,
    repo: &Repo,
    commit: &str,
) -> bool {
    run.by_actions()
        || producers.is_some_and(|p| service::signed(run, p, repo, commit, None).is_some())
}

pub fn attested(
    forge: &dyn Verify,
    source: &dyn Source,
    repo: &Repo,
    subject: Subject,
    run: &CheckRun,
    trust: &Trust,
) -> Result<Result<Attested, String>, ApiError> {
    if let Some(text) = service::carried(run) {
        return Ok(service::check(text, &trust.producers, repo, subject, run));
    }
    // A CI statement names no recipe, so it can't say it ran this one.
    if let Subject::Commit {
        definition: Some(definition),
        ..
    } = subject
    {
        return Ok(Err(format!(
            "the machine defines this check by {definition}, which only a service's statement can attest"
        )));
    }
    if trust.signers.is_empty() {
        return Ok(Err("no trusted signer workflows configured".into()));
    }
    let (signers, fresh) = (trust.signers.as_slice(), trust.fresh.as_deref());
    let full = repo.to_string();
    let Some(job) = forge.job(&full, run.id)? else {
        return Ok(Err("it isn't a GitHub Actions job".into()));
    };
    let run_id = job.run_id;
    let runner = job.runner_name.as_deref();
    let kept: Vec<Artifact> = forge
        .artifacts(&full, run_id)?
        .into_iter()
        .filter(|a| a.name.starts_with(ARTIFACT) && !a.expired)
        .collect();
    if kept.is_empty() {
        return Ok(Err(format!("its run {run_id} kept no attestation")));
    }
    let mut keys = Keyring::new(forge);
    let mut why = Vec::new();
    for a in kept {
        let checked = match unzip(&forge.artifact(&full, a.id)?) {
            Ok(file) => check(&file, keys.for_file(&file)?, repo, subject, run, signers),
            Err(e) => Err(e),
        };
        match checked {
            Ok(claimed) => {
                match placed(
                    forge,
                    source,
                    claimed.signer,
                    fresh,
                    claimed.hosted,
                    runner,
                    &claimed.workflow_sha,
                )? {
                    None => return Ok(Ok(claimed.attested)),
                    Some(not) => why.push(format!("{}: {not}", a.name)),
                }
            }
            Err(e) => why.push(format!("{}: {e}", a.name)),
        }
    }
    Ok(Err(why.join("; ")))
}

/// Why a token isn't counted for where it ran, or `None` when it is: its
/// job on a runner GitHub says is its own (`hosted`) or on `runner`, named
/// as `fresh` names the machine's fresh ones (`docs/ci-attestation.md`,
/// rule 5), and the signer workflow at `workflow_sha`, a commit on its
/// repo's default branch (rule 2). The rules a token can't say alone,
/// which take asking GitHub.
fn placed(
    forge: &dyn Verify,
    source: &dyn Source,
    signer: &Signer,
    fresh: Option<&str>,
    hosted: bool,
    runner: Option<&str>,
    workflow_sha: &str,
) -> Result<Option<String>, ApiError> {
    let fresh_named = fresh
        .filter(|f| !f.is_empty())
        .is_some_and(|f| runner.is_some_and(|r| r.starts_with(f)));
    // A runner that took a job before this one, or takes one beside it as
    // its user, could have asked for this token in its name.
    if !hosted && !fresh_named {
        return Ok(Some(format!(
            "it ran on {}, which wasn't started fresh for it",
            runner.unwrap_or("a runner GitHub doesn't name")
        )));
    }
    if on_main(forge, source, &signer.repo, workflow_sha)? {
        return Ok(None);
    }
    Ok(Some(format!(
        "signed by {} at {workflow_sha}, which isn't on {}'s default branch",
        signer.workflow, signer.repo
    )))
}

/// Whether an attestation the ledger kept for a check run is still what
/// `run` publishes now, so counting it needn't check `run` again. Only a
/// CI one can be: its token names the one check run it's for, which has to
/// be `run`, and `run` must carry no service statement, which would count
/// in its place. A service statement rides in its run's output, which its
/// publisher can rewrite at any time, so it's checked from that output
/// each time it counts, which asks GitHub nothing.
pub fn stands_for(attest: &Attest, run: &CheckRun) -> bool {
    match attest {
        Attest::GithubToken { token, .. } => {
            service::carried(run).is_none()
                && kept_claims(token).and_then(|c| check_run_id(&c)) == Some(run.id)
        }
        Attest::Service { .. } => false,
    }
}

/// A kept token's claims, read without checking its signature again:
/// [`check`] checked it when it was recorded, and the ledger keeps it as
/// it was.
fn kept_claims(token: &str) -> Option<Map<String, Value>> {
    token
        .split('.')
        .nth(1)
        .and_then(|c| unbase(c).ok())
        .and_then(|c| serde_json::from_slice(&c).ok())
}

/// Whether GitHub says a token's job ran on one of its own runners, a VM
/// for each job: its word alone says so.
fn hosted(claims: &Map<String, Value>) -> bool {
    claims.get("runner_environment").and_then(Value::as_str) == Some("github-hosted")
}

/// The check run a token's `check_run_id` claim names.
fn check_run_id(claims: &Map<String, Value>) -> Option<u64> {
    match claims.get("check_run_id") {
        Some(Value::String(id)) => id.parse().ok(),
        Some(Value::Number(id)) => id.as_u64(),
        _ => None,
    }
}

/// Whether a kept token was asked for by one of `signers`' jobs, as its
/// `job_workflow_ref` says: the claim [`check`] held to a trusted signer when
/// it was recorded, under GitHub's signature, and which the ledger keeps as it
/// was.
fn signed_by(token: &str, signers: &[Signer]) -> bool {
    kept_claims(token)
        .as_ref()
        .and_then(|c| c.get("job_workflow_ref"))
        .and_then(Value::as_str)
        .is_some_and(|workflow| matching_signer(workflow, signers).is_some())
}

/// The GitHub-signed `sha` claim of a verified CI OIDC token (for PR runs,
/// GitHub's synthetic candidate merge commit binding exact trunk and head).
pub(crate) fn token_sha(attest: &Attest) -> Option<String> {
    match attest {
        Attest::GithubToken { token, .. } => {
            kept_claims(token).and_then(|c| c.get("sha").and_then(Value::as_str).map(str::to_owned))
        }
        Attest::Service { .. } => None,
    }
}

/// The trusted signer matching a token's `job_workflow_ref`, at some ref.
fn matching_signer<'a>(workflow: &str, signers: &'a [Signer]) -> Option<&'a Signer> {
    signers.iter().find(|signer| asked_by(workflow, signer))
}

/// Whether a token's `job_workflow_ref` is `signer`'s, at some ref.
fn asked_by(workflow: &str, signer: &Signer) -> bool {
    let signer = format!("{signer}@");
    // Anyone's text: cut only where a character ends.
    workflow
        .get(..signer.len())
        .is_some_and(|by| by.eq_ignore_ascii_case(&signer))
}

/// Whether a commit of the signer's repo is on its default branch: the tip,
/// or behind it.
fn on_main(
    forge: &dyn Verify,
    source: &dyn Source,
    repo: &Repo,
    sha: &str,
) -> Result<bool, ApiError> {
    let repo = repo.to_string();
    let trunk = forge.default_branch(&repo)?;
    let Some(tip) = forge.branch(&repo, &trunk)? else {
        return Ok(false);
    };
    if tip == sha {
        return Ok(true);
    }
    match source.merge_base(&repo, sha, &tip) {
        Ok(base) => Ok(base == sha),
        Err(e) if e.cause() == Some(&ApiCause::HttpStatus(404)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// The one file of an attestation's artifact.
fn unzip(zip: &[u8]) -> Result<Vec<u8>, String> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(zip)).map_err(|e| format!("not a zip: {e}"))?;
    let file = archive
        .by_name(FILE)
        .map_err(|e| format!("no {FILE} in it: {e}"))?;
    let mut bytes = Vec::new();
    file.take(MOST + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{FILE} doesn't unzip: {e}"))?;
    if bytes.len() as u64 > MOST {
        return Err(format!("{FILE} is past {MOST} bytes"));
    }
    Ok(bytes)
}

/// An attestation that holds but for where its signer workflow is and
/// which runner ran its job.
#[derive(Debug)]
struct Claimed<'s> {
    attested: Attested,
    signer: &'s Signer,
    workflow_sha: String,
    /// GitHub says its job ran on one of its own runners, a VM for each job.
    hosted: bool,
}

/// A push's or revision's statement, in its predicate's line.
#[derive(Debug, Deserialize)]
struct Predicate {
    result: String,
    revision: Option<Value>,
    tree: String,
    skipped: Vec<String>,
    #[serde(default)]
    log: Option<PredicateLog>,
    /// Why a gate broke when `result` is `error`.
    #[serde(default)]
    error: Option<String>,
}

/// A predicate's log, by its hash.
#[derive(Debug, Deserialize)]
struct PredicateLog {
    sha256: Option<String>,
}

/// Deserialize a JSON field that MUST be present, distinguishing an explicit
/// `null` (`Some(None)`) from a missing key (`None`).
fn present_nullable<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// A negative run's statement, in its predicate's line.
#[derive(Debug, Deserialize)]
struct NegativePredicate {
    result: String,
    revision: Revision,
    #[serde(default, deserialize_with = "present_nullable")]
    tree: Option<Option<String>>,
    tests: Vec<String>,
    checks: Vec<String>,
    skipped: Vec<String>,
    #[serde(default)]
    unrun: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present_nullable")]
    error: Option<Option<String>>,
}

#[derive(Debug, Deserialize)]
struct Revision {
    base: String,
    head: String,
}

/// The matched signer workflow and the commit its token names, once the
/// token's claims say what they can alone of `docs/ci-attestation.md`'s
/// rules: GitHub's issuer (rule 1), `audience` and no other (rules 4 and 6),
/// and one of `signers`' workflows at a commit (rule 2, but for where that
/// commit is).
fn issued<'c, 's>(
    claims: &'c Map<String, Value>,
    audience: &str,
    signers: &'s [Signer],
) -> Result<(&'s Signer, &'c str), String> {
    if signers.is_empty() {
        return Err("no trusted signer workflows configured".into());
    }
    let said = |name: &str| claims.get(name).and_then(Value::as_str).unwrap_or_default();
    if said("iss") != ISSUER {
        return Err(format!("its token's issuer is {:?}", said("iss")));
    }
    let audiences = match claims.get("aud") {
        Some(Value::String(a)) => vec![a.as_str()],
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    if audiences != [audience] {
        return Err(format!("its token's audience isn't {audience}"));
    }
    let workflow = said("job_workflow_ref");
    let signer = matching_signer(workflow, signers)
        .ok_or_else(|| format!("its token was asked for by {workflow:?}"))?;
    let workflow_sha = said("job_workflow_sha");
    if !is_commit(workflow_sha) {
        return Err(format!(
            "its token names no signer commit ({workflow_sha:?})"
        ));
    }
    Ok((signer, workflow_sha))
}

/// An attestation's file as its statement, its last line kept, and then
/// its token: the file's last line.
pub(crate) fn parts(file: &[u8]) -> Result<(String, &str), String> {
    let file = std::str::from_utf8(file).map_err(|_| "it isn't UTF-8")?;
    let (statement, token) = file
        .strip_suffix('\n')
        .and_then(|f| f.rsplit_once('\n'))
        .ok_or("it isn't a statement and then a token")?;
    Ok((format!("{statement}\n"), token))
}

/// Checks an attestation's file, the statement then its token, as one of
/// `run` on `subject`, by one of `signers`: every rule of
/// `docs/ci-attestation.md` but the matched signer's commit being on its
/// default branch and a self-hosted runner's name, which take asking GitHub.
fn check<'s>(
    file: &[u8],
    keys: &[Key],
    repo: &Repo,
    subject: Subject,
    run: &CheckRun,
    signers: &'s [Signer],
) -> Result<Claimed<'s>, String> {
    let (statement, token) = parts(file)?;
    let claims = verified(token, keys)?;
    let said = |name: &str| claims.get(name).and_then(Value::as_str).unwrap_or_default();

    let audience = format!("{AUDIENCE}{}", hex(&Sha256::digest(&statement)));
    let (signer, workflow_sha) = issued(&claims, &audience, signers)?;
    if !said("repository").eq_ignore_ascii_case(&repo.to_string()) {
        return Err(format!("its token is {}'s", said("repository")));
    }
    let check_run = check_run_id(&claims);
    if check_run != Some(run.id) {
        return Err(format!(
            "its token is check run {check_run:?}'s, not {}'s",
            run.id
        ));
    }
    let (result, log, error) = match subject {
        Subject::Commit { commit, tree, .. } => {
            // A PR's token is for GitHub's merge as its event found it,
            // which nothing checks, so only a push's is held to its commit.
            if said("sha") != commit {
                return Err(format!("its token is for {}, not {commit}", said("sha")));
            }
            let (result, log) = pushed(&statement, commit, tree, run)?;
            (result, log, None)
        }
        Subject::Negative { base, head } => {
            let (result, error) = negative(&statement, base, head, run)?;
            (result, None, error)
        }
        Subject::Revision { base, head, tree } => {
            // A PR's run checks GitHub's merge, which its token names and
            // nothing checks: the statement binds base, head, and tree under
            // the signer's signature.
            let (result, log) = revised(&statement, base, head, tree, run)?;
            (result, log, None)
        }
        Subject::Deferred {
            commit,
            tree,
            dispatch_id,
        } => {
            if said("event_name") != "workflow_dispatch" {
                return Err(format!(
                    "its token is for a {:?} event, not a dispatch",
                    said("event_name")
                ));
            }
            let (result, log) = deferred(&statement, commit, tree, dispatch_id, run)?;
            (result, log, None)
        }
    };
    Ok(Claimed {
        attested: Attested {
            attest: Attest::GithubToken {
                statement,
                token: token.to_owned(),
            },
            result,
            log,
            error,
        },
        signer,
        workflow_sha: workflow_sha.to_owned(),
        hosted: hosted(&claims),
    })
}

/// A push's statement, as one of `commit`, whose tree is `tree`, passing as
/// its check run did, and the log hash it signed.
fn pushed(
    statement: &str,
    commit: &str,
    tree: &str,
    run: &CheckRun,
) -> Result<(Outcome, Option<String>), String> {
    let (subject, predicate) = commit_statement(statement)?;
    if subject != commit {
        return Err(format!("its statement is about {subject}, not {commit}"));
    }
    if predicate.revision.is_some_and(|r| !r.is_null()) {
        return Err("its predicate names a revision, not a push".into());
    }
    if predicate.tree != tree {
        return Err(format!("it ran on tree {}, not {tree}", predicate.tree));
    }
    let result = pass_result(&predicate.result, run)?;
    Ok((result, predicate.log.and_then(|l| l.sha256)))
}

/// A PR revision's statement, as its base, its head, and its predicate.
fn revision_statement(statement: &str) -> Result<(&str, &str, Predicate), String> {
    let mut lines = statement.lines();
    let (Some("conary revision v1"), Some(base), Some(head), Some(predicate), None) = (
        lines.next(),
        lines.next(),
        lines.next(),
        lines.next(),
        lines.next(),
    ) else {
        return Err("its statement isn't a revision's subject and a predicate".into());
    };
    let predicate =
        serde_json::from_str(predicate).map_err(|e| format!("its predicate doesn't read: {e}"))?;
    Ok((base, head, predicate))
}

/// A PR revision's gate statement, as one for `head` on `base`, that ran
/// on `tree`, passing as its check run did, and the log hash it signed.
fn revised(
    statement: &str,
    base: &str,
    head: &str,
    tree: &str,
    run: &CheckRun,
) -> Result<(Outcome, Option<String>), String> {
    let (on, of, predicate) = revision_statement(statement)?;
    if (on, of) != (base, head) || !is_commit(on) {
        return Err(format!(
            "its statement is about {of} on {on}, not {head} on {base}"
        ));
    }
    if predicate.revision != Some(serde_json::json!({"base": base, "head": head})) {
        return Err("its predicate's revision isn't its subject's".into());
    }
    if predicate.tree != tree {
        return Err(format!("it ran on tree {}, not {tree}", predicate.tree));
    }
    let result = pass_result(&predicate.result, run)?;
    Ok((result, predicate.log.and_then(|l| l.sha256)))
}

/// A commit's statement, as its subject and its predicate.
fn commit_statement(statement: &str) -> Result<(&str, Predicate), String> {
    let mut lines = statement.lines();
    let (Some("conary commit v1"), Some(subject), Some(predicate), None) =
        (lines.next(), lines.next(), lines.next(), lines.next())
    else {
        return Err("its statement isn't a commit's subject and a predicate".into());
    };
    let predicate =
        serde_json::from_str(predicate).map_err(|e| format!("its predicate doesn't read: {e}"))?;
    Ok((subject, predicate))
}

/// The checks a commit's or revision's attested result says it skipped, so
/// says nothing about: those its CI statement's predicate names, and none for
/// a service's, which reports its one check whole. [`attested`] counts such a
/// result for the checks it ran; whether anything covers the rest is the
/// counting policy's call.
pub fn skipped(attest: &Attest) -> Result<Vec<String>, String> {
    match attest {
        Attest::Service { .. } => Ok(Vec::new()),
        Attest::GithubToken { statement, .. } => match statement.lines().next() {
            Some("conary commit v1") => commit_statement(statement).map(|(_, p)| p.skipped),
            Some("conary revision v1") => revision_statement(statement).map(|(_, _, p)| p.skipped),
            _ => Err("its statement isn't a commit's or revision's subject and a predicate".into()),
        },
    }
}

/// A commit's result, as one that counts: a pass, its check run's
/// conclusion a success. A red gate needs no attestation.
fn pass_result(result: &str, run: &CheckRun) -> Result<Outcome, String> {
    if result != "pass" || run.conclusion.as_deref() != Some("success") {
        return Err(format!(
            "it says {result} and its check run {}",
            run.conclusion.as_deref().unwrap_or("hasn't concluded")
        ));
    }
    Ok(Outcome::Pass)
}

/// A deferred check's statement, as one of `commit`, whose tree is `tree`, for
/// the dispatch `dispatch_id`, passing as its check run did.
fn deferred(
    statement: &str,
    commit: &str,
    tree: &str,
    dispatch_id: &str,
    run: &CheckRun,
) -> Result<(Outcome, Option<String>), String> {
    let mut lines = statement.lines();
    let (Some("conary deferred v1"), Some(subject), Some(named), Some(predicate), None) = (
        lines.next(),
        lines.next(),
        lines.next(),
        lines.next(),
        lines.next(),
    ) else {
        return Err(
            "its statement isn't a deferred run's subject, dispatch id and predicate".into(),
        );
    };
    if subject != commit {
        return Err(format!("its statement is about {subject}, not {commit}"));
    }
    if named != dispatch_id {
        return Err(format!(
            "its statement is for dispatch {named}, not {dispatch_id}"
        ));
    }
    let predicate: Predicate =
        serde_json::from_str(predicate).map_err(|e| format!("its predicate doesn't read: {e}"))?;
    if predicate.revision.is_some_and(|r| !r.is_null()) {
        return Err("its predicate names a revision, not a deferred run".into());
    }
    if predicate.tree != tree {
        return Err(format!("it ran on tree {}, not {tree}", predicate.tree));
    }
    if predicate.result != "pass" || run.conclusion.as_deref() != Some("success") {
        return Err(format!(
            "it says {} and its check run {}",
            predicate.result,
            run.conclusion.as_deref().unwrap_or("hasn't concluded")
        ));
    }
    skipped_none(&predicate.skipped)?;
    Ok((Outcome::Pass, predicate.log.and_then(|l| l.sha256)))
}

/// A negative run's statement, as one of `head` on `base`, its result the
/// one its check run concluded with: `success` for a failure on the old
/// code or nothing to run, `failure` for a pass there or an `error` when
/// the run couldn't tell.
fn negative(
    statement: &str,
    base: &str,
    head: &str,
    run: &CheckRun,
) -> Result<(Outcome, Option<String>), String> {
    let mut lines = statement.lines();
    let (Some("conary negative v1"), Some(on), Some(of), Some(predicate), None) = (
        lines.next(),
        lines.next(),
        lines.next(),
        lines.next(),
        lines.next(),
    ) else {
        return Err("its statement isn't a negative run's subject and a predicate".into());
    };
    if (on, of) != (base, head) {
        return Err(format!(
            "its statement is about {of} on {on}, not {head} on {base}"
        ));
    }
    let predicate: NegativePredicate =
        serde_json::from_str(predicate).map_err(|e| format!("its predicate doesn't read: {e}"))?;
    if (
        predicate.revision.base.as_str(),
        predicate.revision.head.as_str(),
    ) != (base, head)
    {
        return Err(format!(
            "its predicate is about {} on {}",
            predicate.revision.head, predicate.revision.base
        ));
    }
    if predicate.result == "error" {
        let outcome = negative_result(&predicate.result, run)?;
        if let Some(Some(tree)) = predicate.tree.as_ref()
            && !is_commit(tree)
        {
            return Err(format!("its negative tree {tree:?} isn't a tree id"));
        }
        let why = predicate
            .error
            .flatten()
            .filter(|w| !w.trim().is_empty() && !w.contains(['\n', '\r']))
            .ok_or("a negative error says why on one line")?;
        return Ok((outcome, Some(why)));
    }
    skipped_none(&predicate.skipped)?;
    let outcome = negative_result(&predicate.result, run)?;
    if predicate.error.is_some() {
        return Err("only a negative `error` predicate may carry an `error` field".into());
    }
    let Some(tree) = predicate.tree else {
        return Err("its negative predicate omits `tree`".into());
    };
    let Some(unrun) = predicate.unrun else {
        return Err("its negative predicate omits `unrun`".into());
    };
    match outcome {
        Outcome::None => {
            if tree.is_some()
                || !predicate.tests.is_empty()
                || !predicate.checks.is_empty()
                || !unrun.is_empty()
            {
                return Err(
                    "a negative result of `none` must have no tree, tests, checks, or unrun tests"
                        .into(),
                );
            }
            Ok((outcome, None))
        }
        Outcome::Fail | Outcome::Pass => {
            if !unrun.is_empty() {
                return Err(format!(
                    "its negative run left unrun tests: {}",
                    unrun.join(", ")
                ));
            }
            if !tree.as_deref().is_some_and(is_commit) {
                return Err("a negative run must name the tree it ran on".into());
            }
            if predicate.tests.is_empty() || predicate.tests.iter().any(|t| t.trim().is_empty()) {
                return Err("a negative run must name the non-empty tests it judged".into());
            }
            if predicate.checks.is_empty() || predicate.checks.iter().any(|c| c.trim().is_empty()) {
                return Err("a negative run must name the non-empty checks it ran".into());
            }
            Ok((outcome, None))
        }
        Outcome::Error => unreachable!("handled above"),
    }
}

/// A negative's result, its check run's conclusion the one it says:
/// `success` for a failure on the old code or nothing to run, `failure`
/// for a pass there or an `error` when the run couldn't tell.
fn negative_result(result: &str, run: &CheckRun) -> Result<Outcome, String> {
    let (outcome, concluded) = match result {
        "fail" => (Outcome::Fail, "success"),
        "none" => (Outcome::None, "success"),
        "pass" => (Outcome::Pass, "failure"),
        "error" => (Outcome::Error, "failure"),
        other => {
            return Err(format!(
                "it says {other:?}, which isn't a negative's result"
            ));
        }
    };
    if run.conclusion.as_deref() != Some(concluded) {
        return Err(format!(
            "it says {result} and its check run {}",
            run.conclusion.as_deref().unwrap_or("hasn't concluded")
        ));
    }
    Ok(outcome)
}

/// A negative counts only whole: one that skipped some checks says nothing
/// about where its new tests would pass or fail in them.
fn skipped_none(skipped: &[String]) -> Result<(), String> {
    if skipped.is_empty() {
        return Ok(());
    }
    Err(format!(
        "it skipped {}, so it says nothing about them",
        skipped.join(", ")
    ))
}

pub(crate) fn is_commit(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub mod ci;
mod gate_error;
pub use gate_error::gate_error;
pub mod job;
mod keys;
use keys::unbase;
pub(crate) use keys::{Keyring, verified};
pub mod make;
mod oidc;
pub mod service;

#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
mod tests;
