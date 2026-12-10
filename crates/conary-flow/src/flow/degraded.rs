//! Degraded outcomes (burrow's `docs/CANON.md`,
//! "Degraded paths"): a path that half-worked and went on without its
//! answer. A pass collects each one it meets, names it in the PR's
//! decision, counts it as its check's failure, and appends it to the ledger
//! once while it lasts; when the same path works again for the same
//! revision, it appends the op that clears it.
use super::persist::Result;
use conary_core::Store;
use conary_core::op::{Body, DEGRADED_WHY, Repo};
use serde::{Deserialize, Serialize};

pub use conary_core::op::{Degraded, Mark, Reading};

/// One degraded path, as a decision names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Degradation {
    #[serde(flatten)]
    pub what: Degraded,
    /// What failed, by its kind ([`why`]).
    pub why: String,
    /// Since when the ledger has held it degraded, in seconds, when it
    /// does: so a wait on it says how long it has lasted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<u64>,
}

impl Degradation {
    pub(crate) fn new(what: Degraded, why: String) -> Self {
        Self {
            what,
            why,
            since: None,
        }
    }
}

impl std::fmt::Display for Degradation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.what, self.why)
    }
}

/// Something that read but doesn't say what it should hold, for a fixed
/// reason: what it said is never kept.
#[derive(Debug)]
pub(crate) struct Unparsed(pub &'static str);
impl std::fmt::Display for Unparsed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Unparsed {}

/// How [`why`] begins when GitHub couldn't be asked for a cause that
/// passes ([`crate::ApiError::passes`]), followed by the cause.
const LATER: &str = "GitHub unavailable: ";

/// Why a check run's read degraded when its suite isn't in the snapshot,
/// read a moment apart, yet: GitHub lagging, which passes.
pub(crate) const UNSHOWN: &str = "a check run's suite wasn't in the snapshot";

/// Whether `d` failed only for a cause that says "try later" (Conary#678):
/// GitHub couldn't be asked just now, or a snapshot that doesn't show a
/// run's suite yet. It says nothing of the PR. A read GitHub refused, one
/// cut short by its size, or an answer that doesn't parse may fail the same
/// way every time.
pub(crate) fn later(d: &Degradation) -> bool {
    d.why.starts_with(LATER) || d.why == UNSHOWN
}

/// What scope's look again found changed since the decision read it, so
/// the decision's permission doesn't stand: the next decision reads it.
#[derive(Debug)]
pub(crate) struct Changed(pub &'static str);
impl std::fmt::Display for Changed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Changed {}

/// Whether an effect's `error` says nothing of the PR that the next
/// decision won't read for itself (Conary#678): GitHub couldn't be asked
/// just now for a cause that passes, a read before its permission was used
/// that degraded only for one ([`later`]), or what the decision read
/// changed since ([`Changed`]). Anything else, GitHub refusing the effect
/// first, is a failed step.
pub(crate) fn passes(error: &(dyn std::error::Error + 'static)) -> bool {
    if let Some(withdrawn) = error.downcast_ref::<Withdrawn>() {
        return withdrawn.0.iter().all(later);
    }
    if error.is::<Changed>() {
        return true;
    }
    let mut chain = std::iter::successors(Some(error), |e| e.source());
    let api = chain.find_map(|e| e.downcast_ref::<crate::ApiError>());
    api.is_some_and(crate::ApiError::passes)
}

/// What failed, from the error's kind alone: never the text a file, a
/// plugin or GitHub put in it, since the ledger keeps it for good. GitHub
/// unavailable says its cause ([`crate::api::ApiCause`]): a status and a
/// kind, never a header, a URL or a token.
pub fn why(error: &(dyn std::error::Error + 'static)) -> String {
    let error = match error.downcast_ref::<super::jobs::Unreadable>() {
        Some(e) => &*e.0,
        None => error,
    };
    let why = if let Some(e) = error.downcast_ref::<Unparsed>() {
        e.0.to_owned()
    } else if let Some(e) = error.downcast_ref::<serde_json::Error>() {
        format!(
            "it isn't what it should hold: {:?} error at line {}, column {}",
            e.classify(),
            e.line(),
            e.column()
        )
    } else if let Some(e) = error.downcast_ref::<std::io::Error>() {
        format!("it can't be read: {:?}", e.kind())
    } else if let Some(e) = error.downcast_ref::<crate::ApiError>() {
        let base = if e.passes() {
            LATER
        } else if e.unavailable {
            "GitHub couldn't answer it whole: "
        } else {
            "GitHub refused the read: "
        };
        match e.cause() {
            Some(cause) => format!("{base}{cause}"),
            None => base.trim_end_matches(": ").into(),
        }
    } else {
        "the read failed".into()
    };
    let mut end = why.len().min(DEGRADED_WHY);
    while !why.is_char_boundary(end) {
        end -= 1;
    }
    why[..end].to_owned()
}

/// What a decision's reads met: each read that failed or stopped short,
/// and each one that was taken and answered, which clears a degradation the
/// ledger holds for it ([`record`]'s `ran`). A read that was never taken
/// clears nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reads {
    pub met: Vec<Degradation>,
    pub answered: std::collections::BTreeSet<Degraded>,
}
impl Reads {
    /// `read` failed or stopped short, for the reason `why`.
    pub(crate) fn met(&mut self, read: Reading, why: String) {
        self.meet(Degraded::Read { read }, why);
    }
    /// Looking up `check`'s attestation or run metadata couldn't reach GitHub.
    pub(crate) fn lookup(&mut self, check: String, why: String) {
        self.meet(Degraded::Lookup { check }, why);
    }
    fn meet(&mut self, what: Degraded, why: String) {
        if !self.met.iter().any(|d| d.what == what) {
            self.met.push(Degradation::new(what, why));
        }
    }
    /// `read` was taken and answered in full.
    pub(crate) fn answered(&mut self, read: Reading) {
        self.answered.insert(Degraded::Read { read });
    }
    /// `mark` was read from the PR's comments: every one of them parsed,
    /// or one didn't, for the fixed reason `unparsed`.
    pub(crate) fn mark(&mut self, mark: Mark, unparsed: Option<&'static str>) {
        match unparsed {
            Some(why) => self.meet(Degraded::Mark { mark }, why.into()),
            None => {
                self.answered.insert(Degraded::Mark { mark });
            }
        }
    }
    /// `read`'s answer, if it gave one: a read whose failure the decision
    /// goes on past, holding what it was for failed.
    pub(crate) fn take<T, E: std::error::Error + 'static>(
        &mut self,
        read: Reading,
        answer: std::result::Result<T, E>,
    ) -> Option<T> {
        match answer {
            Ok(answer) => {
                self.answered(read);
                Some(answer)
            }
            Err(e) => {
                self.met(read, why(&e));
                None
            }
        }
    }
    /// `read`'s answer, or the decision's end: a read the decision can't go
    /// on without.
    pub(crate) fn ask<T>(
        &mut self,
        read: Reading,
        answer: std::result::Result<T, crate::ApiError>,
    ) -> std::result::Result<T, ReadError> {
        match answer {
            Ok(answer) => {
                self.answered(read);
                Ok(answer)
            }
            Err(error) => Err(ReadError::new(read, error)),
        }
    }
    /// Everything `other` met and answered, too.
    pub(crate) fn extend(&mut self, other: Self) {
        for d in other.met {
            if !self.met.iter().any(|m| m.what == d.what) {
                self.met.push(d);
            }
        }
        self.answered.extend(other.answered);
    }
}

/// A read the decision can't go on without that failed: what degraded,
/// GitHub's error, which it shows as, and what the reads before it met and
/// answered, which are recorded and cleared with it.
#[derive(Debug)]
pub struct ReadError {
    pub degradation: Box<Degradation>,
    pub error: crate::ApiError,
    pub reads: Box<Reads>,
}
impl ReadError {
    pub(crate) fn new(read: Reading, error: crate::ApiError) -> Self {
        let why = why(&error);
        Self::with(read, why, error)
    }
    /// A read GitHub answered whose answer can't be used, for the fixed
    /// reason `why`.
    pub(crate) fn with(read: Reading, why: String, error: crate::ApiError) -> Self {
        Self {
            degradation: Box::new(Degradation::new(Degraded::Read { read }, why)),
            error,
            reads: Box::default(),
        }
    }
    /// Everything this read met: it, then the reads before it that
    /// degraded.
    pub(crate) fn met(&self) -> Vec<Degradation> {
        let mut met = vec![(*self.degradation).clone()];
        met.extend(
            self.reads
                .met
                .iter()
                .filter(|d| d.what != self.degradation.what)
                .cloned(),
        );
        met
    }
}
impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}
impl std::error::Error for ReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}
/// Reads and answers that answered the decision and failed or stopped
/// short when its permission was about to be used: the permission is
/// withdrawn, and the pass records and names them.
#[derive(Debug)]
pub(crate) struct Withdrawn(pub Vec<Degradation>);
impl std::fmt::Display for Withdrawn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut each = self.0.iter();
        if let Some(first) = each.next() {
            write!(f, "{first}")?;
        }
        for d in each {
            write!(f, ", {d}")?;
        }
        f.write_str(" before permission was used")
    }
}
impl std::error::Error for Withdrawn {}

fn pending(
    ledger: &conary_core::Ledger,
    repo: &Repo,
    pr: u64,
    seen: &[Degradation],
    ran: impl Fn(&Degraded) -> bool,
) -> Vec<Body> {
    let Some(change) = ledger.by_pr(repo, pr) else {
        return Vec::new();
    };
    let Some(revision) = change.current else {
        return Vec::new();
    };
    let id = change.id;
    let active: Vec<Degraded> = change.degraded(revision).map(|d| d.what.clone()).collect();
    let mut ops = Vec::new();
    for d in seen {
        if !active.contains(&d.what) {
            ops.push(Body::Degraded {
                change: id,
                revision,
                what: d.what.clone(),
                why: d.why.clone(),
            });
        }
    }
    for what in active {
        if ran(&what) && !seen.iter().any(|d| d.what == what) {
            ops.push(Body::Restored {
                change: id,
                revision,
                what,
            });
        }
    }
    ops
}

/// Whether [`record`] would append a `Degraded` or `Restored` op for
/// `(repo, pr)` against `ledger`.
pub(crate) fn needs_write(
    ledger: Option<&conary_core::Ledger>,
    repo: &Repo,
    pr: u64,
    seen: &[Degradation],
    ran: impl Fn(&Degraded) -> bool,
) -> bool {
    ledger.is_some_and(|l| !pending(l, repo, pr, seen, ran).is_empty())
}

/// Bring the ledger in line with what this pass met of one PR's degraded
/// paths: each path `seen` that the ledger doesn't hold degraded for the
/// change's current revision is recorded, and each one it holds that `ran`
/// says this pass took again, and that wasn't seen, is cleared. A PR the
/// ledger hasn't seen yet has nothing to record against: its decision still
/// names what degraded.
pub(crate) fn record(
    store: &mut Store,
    repo: &Repo,
    pr: u64,
    seen: &[Degradation],
    ran: impl Fn(&Degraded) -> bool,
) -> Result<()> {
    for op in pending(store.ledger(), repo, pr, seen, ran) {
        store.record(op)?;
    }
    Ok(())
}

/// The degradations the ledger holds for the PR's current revision that
/// this pass didn't take again, so a decision still names them.
pub(crate) fn held(ledger: Option<&conary_core::Ledger>, repo: &Repo, pr: u64) -> Vec<Degradation> {
    let Some(change) = ledger.and_then(|l| l.by_pr(repo, pr)) else {
        return Vec::new();
    };
    let Some(revision) = change.current else {
        return Vec::new();
    };
    change
        .degraded(revision)
        .map(|d| Degradation {
            what: d.what.clone(),
            why: d.why.clone(),
            since: u64::try_from(d.at / 1000).ok(),
        })
        .collect()
}

/// The decision for a PR whose record didn't read: it waits, naming what
/// degraded. Nothing in the record counts, and nothing acts for it.
pub(crate) fn waiting(
    found: &[Degradation],
    again: impl Fn(&Degraded) -> bool,
    priority: super::Level,
    ledger: Option<&conary_core::Ledger>,
    repo: &Repo,
    pr: u64,
) -> super::Next {
    let mut next = super::Next {
        stage: super::Stage::None,
        step: super::Step::Wait { until: None },
        description: String::new(),
        wait_until: None,
        overdue_at: None,
        queued: None,
        recovery: None,
        proof: None,
        deadline: None,
        wait_on: None,
        on_usage: false,
        owner_notice: None,
        switches: Vec::new(),
        priority,
        degraded: Vec::new(),
        owner: None,
    };
    wait(&mut next, found);
    name(&mut next, found, Vec::new(), again, ledger, repo, pr);
    next
}

/// Whether `what` makes the PR [`wait`] on it at no stage: a record, an
/// answer or a mark that didn't read, which leaves nothing to go on with.
/// A lookup or a read holds what it was for failed itself.
pub(crate) fn waits(what: &Degraded) -> bool {
    match what {
        Degraded::Record | Degraded::Answer { .. } | Degraded::Mark { .. } => true,
        Degraded::Lookup { .. } | Degraded::Read { .. } => false,
    }
}

/// What counts the PR's checks failed ([`wait`]): its degraded record and
/// answers (`read`), and each mark its `reads` met. The one list both its
/// decision and the proof queue's discovery of it wait on, so a PR kept
/// from work holds no place ahead of another's proof.
pub(crate) fn failing(read: &[Degradation], reads: &Reads) -> Vec<Degradation> {
    read.iter()
        .chain(reads.met.iter().filter(|d| waits(&d.what)))
        .cloned()
        .collect()
}

/// A degraded record, answer or mark (`read`) counts as its check's
/// failure: the PR waits on it, at no stage, so nothing is granted (a wait
/// at the train stage with a seat would be), whatever else it would do but
/// stop work.
pub(crate) fn wait(next: &mut super::Next, read: &[Degradation]) {
    let Some(first) = read.first() else {
        return;
    };
    if matches!(next.step, super::Step::StopJob(_)) {
        return;
    }
    next.stage = super::Stage::None;
    next.step = super::Step::Wait { until: None };
    next.wait_until = None;
    next.proof = None;
    next.deadline = None;
    next.wait_on = None;
    next.description = match read.len() {
        1 => format!("Degraded: {first}"),
        n => format!("Degraded: {first}, and {} more", n - 1),
    }
    .chars()
    .take(140)
    .collect();
}

/// Name every degraded path of the PR in its decision: what this pass met
/// reading its record and answers (`read`) and its evidence (`lookups`),
/// and what the ledger still holds for its revision that this pass didn't
/// take again (`again`, the same test [`record`] clears by, so a dry run
/// names what a writing pass would leave). A degraded record or answer has
/// already made the PR [`wait`], and a lookup that couldn't tell has already
/// kept its landing from being granted.
pub(crate) fn name(
    next: &mut super::Next,
    read: &[Degradation],
    lookups: Vec<Degradation>,
    again: impl Fn(&Degraded) -> bool,
    ledger: Option<&conary_core::Ledger>,
    repo: &Repo,
    pr: u64,
) {
    let mut named: Vec<Degradation> = read.iter().cloned().chain(lookups).collect();
    for d in held(ledger, repo, pr) {
        if !again(&d.what) && !named.iter().any(|n| n.what == d.what) {
            named.push(d);
        }
    }
    dated(&mut named, ledger, repo, pr);
    next.degraded = named;
}

/// Each of `named` the ledger holds degraded for the PR's current
/// revision, dated from when it was recorded.
pub(crate) fn dated(
    named: &mut [Degradation],
    ledger: Option<&conary_core::Ledger>,
    repo: &Repo,
    pr: u64,
) {
    let held = held(ledger, repo, pr);
    for d in named.iter_mut() {
        if let Some(h) = held.iter().find(|h| h.what == d.what) {
            d.since = h.since;
        }
    }
}
