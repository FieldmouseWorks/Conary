//! Re-read all permission inputs, including producer generations and worker
//! answers. Cosmetic controller labels are the only excluded PR metadata.
//! Non-granting cleanup also allows the expected exit of cancelled workers.
use super::persist::Result;
use super::*;
use conary_core::Ledger;

/// `ledger` is the ledger as it stands now, so a raise another writer
/// recorded since the decision read it withdraws the permission.
pub(crate) fn current<G: Write>(
    pass: &Pass<'_>,
    github: &G,
    f: &Facts,
    record: &Record,
    ledger: Option<&Ledger>,
) -> Result<()> {
    validate(pass, github, f, record, ledger, false)
}

/// The same PR scope check, allowing only the completion of work that was
/// pending at observation and is now marked cancelled. Remote inputs and
/// workers that were not cancelled are still compared freshly.
pub(crate) fn cleanup<G: Write>(
    pass: &Pass<'_>,
    github: &G,
    f: &Facts,
    record: &Record,
    ledger: Option<&Ledger>,
) -> Result<()> {
    validate(pass, github, f, record, ledger, true)
}
fn validate<G: Write>(
    pass: &Pass<'_>,
    github: &G,
    f: &Facts,
    record: &Record,
    ledger: Option<&Ledger>,
    cleanup: bool,
) -> Result<()> {
    // What degraded now that didn't when the decision read: what it
    // answered and the scope's read can't use withdraws the permission.
    let known = |d: &super::degraded::Degradation| {
        f.unreadable
            .iter()
            .chain(&f.reads.met)
            .any(|o| o.what == d.what)
    };
    let fresh = read_hydrated(
        pass, github, &f.repo, f.number, record, ledger, &f.working, cleanup, known,
    )?;
    if fresh.changes_requested && !f.changes_requested {
        return Err(Box::new(super::degraded::Changed(
            "Review changes were requested before permission was used",
        )));
    }
    // An answer the decision read that doesn't read now, or a read of
    // GitHub that answered it and fails or stops short now. Cleanup leaves
    // out stopped work it doesn't read, so only a new one counts.
    let new: Vec<_> = fresh
        .unreadable
        .iter()
        .chain(&fresh.reads.met)
        .filter(|d| !known(d))
        .cloned()
        .collect();
    if !new.is_empty() {
        return Err(Box::new(super::degraded::Withdrawn(new)));
    }
    let labels = |f: &Facts| {
        f.labels
            .iter()
            .filter(|l| !f.settings.stage_labels.owns(l))
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
    };
    if fresh.revision != f.revision
        || fresh.base_tip != f.base_tip
        || fresh.open != f.open
        || fresh.draft != f.draft
        || fresh.complete != f.complete
        || labels(&fresh) != labels(f)
        || fresh.labelled_by != f.labelled_by
        || fresh.open_threads != f.open_threads
        || fresh.reviewers != f.reviewers
        || fresh.changes_requested != f.changes_requested
        || fresh.owner_approved != f.owner_approved
        || fresh.judgment != f.judgment
        || fresh.judgment_generation != f.judgment_generation
        || fresh.carried != f.carried
        || fresh.discussion() != f.discussion()
        || fresh.major != f.major
        || fresh.major_generation != f.major_generation
        || fresh.proof_data.records != f.proof_data.records
        || fresh.proof != f.proof
        || fresh.jobs != f.jobs
        || fresh.threads != f.threads
        || fresh.checks != f.checks
        || fresh.uncertain != f.uncertain
        || fresh.deferred != f.deferred
        || fresh.deferred_failures != f.deferred_failures
        || fresh.classified != f.classified
        || fresh.opened_by.id != f.opened_by.id
        || fresh.trusted != f.trusted
        || fresh.authorship_known != f.authorship_known
        || fresh.needs_judge != f.needs_judge
        || fresh.judge_asked != f.judge_asked
        || fresh.author != f.author
        || fresh.bot_edited != f.bot_edited
        || fresh.gate_edited != f.gate_edited
        || fresh.release_at != f.release_at
        || fresh.dependency != f.dependency
        || fresh.merging != f.merging
    {
        return Err(Box::new(super::degraded::Changed(
            "PR decision scope changed before permission or execution",
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn read_hydrated<G: Write>(
    pass: &Pass<'_>,
    github: &G,
    repo: &conary_core::op::Repo,
    pr: u64,
    record: &Record,
    ledger: Option<&Ledger>,
    working: &std::collections::BTreeSet<String>,
    cleanup: bool,
    known: impl Fn(&super::degraded::Degradation) -> bool,
) -> Result<Facts> {
    let mut fresh = super::read::read_with_record(
        github,
        repo,
        pr,
        pass.policy,
        pass.config.settings(),
        &pass.config.trusted_authors,
        Some(record),
    )
    .map_err(|e| -> super::persist::Error {
        let mut new = vec![(*e.degradation).clone()];
        new.extend(e.met().into_iter().skip(1).filter(|d| !known(d)));
        Box::new(super::degraded::Withdrawn(new))
    })?;
    super::approval::labeller(github, &mut fresh, &record.memory);
    if cleanup {
        super::observe::hydrate_cleanup(&mut fresh, record, pass.now, working)?;
    } else {
        super::observe::hydrate(&mut fresh, record, pass.now, true)?;
    }
    let mut memory = record.memory.clone();
    super::ledger::raised(&mut fresh, &mut memory, ledger);
    super::observe::issuances(&mut fresh, &memory);
    fresh.dispatches.clone_from(&record.dispatches);
    super::deferred::hydrate(github, &mut fresh, pass.config.evidence.as_ref(), pass.now)?;
    super::uncertain::hydrate(github, &mut fresh, pass.config.evidence.as_ref());
    super::proved::hydrate_kept(&mut fresh, pass.config.evidence.as_ref(), &record.proved);
    Ok(fresh)
}

#[cfg(test)]
pub(crate) fn read_for_test<G: Write>(
    pass: &Pass<'_>,
    github: &G,
    repo: &conary_core::op::Repo,
    pr: u64,
    record: &Record,
    ledger: Option<&Ledger>,
) -> Result<Facts> {
    read_hydrated(
        pass,
        github,
        repo,
        pr,
        record,
        ledger,
        &Default::default(),
        false,
        |_| false,
    )
}
