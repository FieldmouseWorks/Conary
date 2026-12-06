//! A verdict carried from one head of a PR to a later one: the carry rule,
//! one implementation for every verdict bound to a head ([`kept`]), and the
//! judge's verdict it carries ([`Carried`]).
//!
//! An earlier head `H` carries to the head now, `T`, only when `T` is `H`
//! with merges of the base branch on top of it and nothing else
//! ([`merged`]), and `T`'s own change, its diff from its merge base with the
//! base (`B_now`), matches `H`'s from `H`'s merge base (`B_then`), each diff
//! read whole ([`diff::parse`]):
//! - when both diffs are byte for byte equal and every section names its
//!   non-binary blobs, the base left every PR file untouched and `T` holds it
//!   as `H` does;
//! - when the base edited a PR text file elsewhere (`B_then..B_now`, read
//!   whole), every base hunk in that file must be strictly non-overlapping and
//!   non-adjacent with every PR hunk and outside its context, the blob ids and
//!   pre-image mode must chain, and every PR hunk in `T` must hold the exact
//!   same lines shifted by the exact cumulative delta of base hunks above it,
//!   proving both identical shifted PR hunks and that `T`'s tree is git's
//!   clean three-way merge of `H`'s change onto `B_now`;
//! - a rename or mode change alone (naming no blob) carries only when the
//!   base's own comparison (`B_then..B_now`) confirms the base touched neither
//!   path.
//!
//! A merge that resolved a conflict, edited a line, moved an edit without a
//! matching base shift, or overlapped a base edit carries nothing; nor does a
//! binary file (whose blobs are named only by abbreviated ids an author can
//! collide). Trees are never compared directly, since equal trees alone carry
//! nothing. Any read that fails or stops short carries nothing and is the
//! decision's degraded read ([`super::degraded`]).
mod diff;

use std::collections::{BTreeMap, BTreeSet};

use conary_core::Class;
use conary_core::policy::Paths;

use super::degraded::{Reading, Reads};
use super::{Discussion, Facts, JudgeIssuance, Judged, Judgment, Revision};
use crate::api::History;

/// What the decision read of the head now that the rule reads too.
#[derive(Clone, Copy)]
pub(super) struct Head<'a> {
    /// Its commits its base doesn't reach, `None` when they didn't read.
    pub line: Option<&'a History>,
    /// The files it changes from its merge base with the base.
    pub files: &'a Paths,
}

/// Memoizes the head's diff, its merge base with `base`, and [`kept`] answers
/// across every carry check in one pass read (gates, reviewers and the judge),
/// so each commit's files, merge base and diff are read from GitHub at most
/// once.
pub(super) struct Checker<'a> {
    source: &'a dyn super::Read,
    repo: &'a str,
    base: &'a str,
    head_sha: &'a str,
    head: Head<'a>,
    diff: Option<Option<String>>,
    head_base: Option<Option<String>>,
    kept: BTreeMap<String, bool>,
}

impl<'a> Checker<'a> {
    pub(super) fn new(
        source: &'a dyn super::Read,
        repo: &'a str,
        base: &'a str,
        head_sha: &'a str,
        head: Head<'a>,
    ) -> Self {
        Self {
            source,
            repo,
            base,
            head_sha,
            head,
            diff: None,
            head_base: None,
            kept: BTreeMap::new(),
        }
    }

    /// The head's diff from `base`, read at most once.
    pub(super) fn diff(&mut self, reads: &mut Reads) -> Option<String> {
        self.diff
            .get_or_insert_with(|| {
                reads.take(
                    Reading::Diff,
                    self.source.diff(self.repo, self.base, self.head_sha),
                )
            })
            .clone()
    }

    /// Whether [`kept`] holds between `earlier` and the head now, evaluated at
    /// most once per earlier commit.
    pub(super) fn kept(&mut self, earlier: &str, reads: &mut Reads) -> bool {
        if let Some(&answer) = self.kept.get(earlier) {
            return answer;
        }
        let source = self.source;
        let repo = self.repo;
        let base = self.base;
        let head_sha = self.head_sha;
        let head = self.head;
        let diff_cache = &mut self.diff;
        let mut diff = |reads: &mut Reads| -> Option<String> {
            diff_cache
                .get_or_insert_with(|| reads.take(Reading::Diff, source.diff(repo, base, head_sha)))
                .clone()
        };
        let head_base_cache = &mut self.head_base;
        let mut head_base = |reads: &mut Reads| -> Option<String> {
            head_base_cache
                .get_or_insert_with(|| {
                    reads.take(Reading::Fork, source.merge_base(repo, base, head_sha))
                })
                .clone()
        };
        let answer = kept(
            source,
            repo,
            base,
            earlier,
            head,
            &mut diff,
            &mut head_base,
            reads,
        );
        self.kept.insert(earlier.to_owned(), answer);
        answer
    }
}

/// The carry rule: whether the head now, read as `head`, its diff from `base`
/// (`diff`, read at most once), and its merge base with `base` (`head_base`,
/// read at most once when needed), holds exactly the own change of its earlier
/// head `judged` — unchanged or shifted only by non-overlapping base edits.
/// Every read it makes that fails or stops short is met in `reads`.
#[allow(clippy::too_many_arguments)]
pub(super) fn kept(
    source: &dyn super::Read,
    repo: &str,
    base: &str,
    judged: &str,
    head: Head<'_>,
    diff: &mut dyn FnMut(&mut Reads) -> Option<String>,
    head_base: &mut dyn FnMut(&mut Reads) -> Option<String>,
    reads: &mut Reads,
) -> bool {
    // A comparison that didn't read or stopped short is degraded already,
    // where it was read. A file list GitHub cut is the PR's size, not a
    // read that failed: it carries nothing, and degrades nothing.
    if head.files.cut || !head.line.is_some_and(|line| merged(line, judged).is_ok()) {
        return false;
    }
    let Some(now) = diff(reads) else {
        return false;
    };
    let now_sections = match diff::parse(&now, head.files) {
        Ok(sections) => sections,
        Err(why) => {
            reads.met(Reading::Diff, why.into());
            return false;
        }
    };
    if now_sections.iter().any(|s| s.binary) {
        return false;
    }
    let Some(then_files) = reads.take(Reading::Files, source.files(repo, base, judged)) else {
        return false;
    };
    if then_files.cut {
        return false;
    }
    let Some(then) = reads.take(Reading::Diff, source.diff(repo, base, judged)) else {
        return false;
    };
    let then_sections = match diff::parse(&then, &then_files) {
        Ok(sections) => sections,
        Err(why) => {
            reads.met(Reading::Diff, why.into());
            return false;
        }
    };
    if then_sections.iter().any(|s| s.binary) {
        return false;
    }
    // Fast path: identical whole diffs with every section naming its blobs.
    if now == then && now_sections.iter().all(|s| s.index.is_some()) {
        return true;
    }
    // Check structural compatibility before spending base-comparison reads.
    let Some(plan) = diff::plan(&then_sections, &now_sections) else {
        return false;
    };
    let Some(b_then) = reads.take(Reading::Fork, source.merge_base(repo, base, judged)) else {
        return false;
    };
    let Some(b_now) = head_base(reads) else {
        return false;
    };
    // If the base didn't advance between the judged head and now, no hunk can
    // have shifted, while rename/mode-only files are untouched by the base.
    if b_then == b_now {
        return plan.shifted.is_empty();
    }
    let Some(ancestor) = reads.take(Reading::Fork, source.merge_base(repo, &b_then, &b_now)) else {
        return false;
    };
    if ancestor != b_then {
        return false;
    }
    let Some(base_files) = reads.take(Reading::Files, source.files(repo, &b_then, &b_now)) else {
        return false;
    };
    if base_files.cut {
        reads.met(
            Reading::Files,
            "GitHub listed only so many of the comparison's files".into(),
        );
        return false;
    }
    if plan
        .untouched
        .iter()
        .any(|path| diff::base_touched(&base_files, path))
    {
        return false;
    }
    if plan.shifted.is_empty() {
        return true;
    }
    if !plan.shifted.iter().all(|(s_then, _)| {
        s_then
            .paths
            .is_some_and(|(old, _)| diff::base_touched(&base_files, old))
    }) {
        return false;
    }
    let Some(base_diff) = reads.take(Reading::Diff, source.diff(repo, &b_then, &b_now)) else {
        return false;
    };
    let base_sections = match diff::parse(&base_diff, &base_files) {
        Ok(sections) => sections,
        Err(why) => {
            reads.met(Reading::Diff, why.into());
            return false;
        }
    };
    diff::verify_shifted(&plan.shifted, &base_sections)
}

/// Whether `line`, the head's commits its base doesn't reach (as GitHub
/// compares them), is the line of its earlier head `judged` with merges of
/// the base alone on top: `judged` is in it, and every commit of it that
/// `judged` doesn't reach is a merge of two parents, one in the line and
/// the other the base's (a parent outside the line is one the base
/// reaches). A rebase leaves `judged` out of the line; any other commit,
/// or a merge of another branch, is a change of the PR's own.
pub(super) fn merged(line: &History, judged: &str) -> Result<(), &'static str> {
    if !line.complete {
        return Err("GitHub's comparison stopped short of the head's commits");
    }
    let parents: BTreeMap<&str, Vec<&str>> = line
        .commits
        .iter()
        .map(|c| {
            let of = c.parents.iter().map(|p| p.sha.as_str()).collect();
            (c.sha.as_str(), of)
        })
        .collect();
    if !parents.contains_key(judged) {
        return Err("the head isn't the judged head's line: it was rebased or replaced");
    }
    let mut reached = BTreeSet::new();
    let mut todo = vec![judged];
    while let Some(sha) = todo.pop() {
        if reached.insert(sha) {
            todo.extend(parents[sha].iter().filter(|p| parents.contains_key(*p)));
        }
    }
    let merges = parents
        .iter()
        .filter(|(sha, _)| !reached.contains(*sha))
        .all(|(_, of)| {
            of.len() == 2 && of.iter().filter(|p| parents.contains_key(*p)).count() == 1
        });
    if merges {
        Ok(())
    } else {
        Err("a commit since the judged head is not a merge of its base")
    }
}

/// Whether `diff`, a comparison GitHub gave as a diff, is whole: one
/// section for each of the `files` the same comparison changes, which
/// GitHub listed in full; every hunk holding the lines its header counts;
/// and every section that changes a file's content naming its blobs (its
/// `index` line). A line no diff holds fails it too. Err is why, a fixed
/// reason.
#[cfg(test)]
pub(super) fn whole(diff: &str, files: &Paths) -> Result<(), &'static str> {
    diff::parse(diff, files).map(|_| ())
}

/// Whether a judgment of `judged` may carry to the revision `now` at all:
/// it judged another head of the PR, under `now`'s base and description.
pub(super) fn under(judged: &Revision, now: &Revision) -> bool {
    judged.head != now.head && judged.base == now.base && judged.description == now.description
}

/// A judgment of an earlier head of the PR that its head now carries: the
/// carry rule holds between them ([`kept`]), the base and description it was
/// judged under are the PR's now, and it said `pass` or `owner` on a basis,
/// which must still cover the reasons and discussion now
/// ([`Judged::covers`]). It stays its own revision's: nothing is issued for
/// the head now, and its evidence is its own receipt on the head it judged
/// ([`super::evidence`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Carried {
    /// The judgment, of the revision it judged.
    pub judged: Judged,
    /// Its issuance's generation, which its receipt binds.
    pub generation: u64,
}
impl Carried {
    /// What the issuance of `judged` at `generation` carries to the revision
    /// `now`, if it may carry at all: a `pass` or `owner` verdict on a
    /// basis, of a revision [`under`] `now`. After a fail or misdescribed
    /// verdict a new head is judged afresh.
    pub(super) fn of(judged: Judged, generation: u64, now: &Revision) -> Option<Self> {
        (matches!(judged.verdict, Judgment::Pass | Judgment::Owner)
            && judged.basis.is_some()
            && under(&judged.revision, now))
        .then_some(Self { judged, generation })
    }
    /// Whether it covers every reason in `required` and `discussion` now, as
    /// a judgment of the head now would ([`Judged::covers`]), on the id
    /// digest alone: a judgment on the login digest from before it speaks
    /// only for the head it judged.
    pub(super) fn covers(&self, required: &[super::Trigger], discussion: &Discussion) -> bool {
        self.judged.covers(required, discussion)
            && self
                .judged
                .basis
                .as_ref()
                .is_some_and(|b| b.context == discussion.context())
    }
}

/// What the judgments in `judges` may carry to the revision `now`, the
/// carry rule unread ([`kept`]): of the other heads' judgments under its
/// base and description, the one at the newest generation, if it may carry
/// at all ([`Carried::of`]). An older one never does, and two revisions at
/// the newest generation, which the producer never issues, carry nothing.
pub(super) fn newest(judges: &JudgeIssuance, now: &Revision) -> Option<Carried> {
    let earlier = || judges.iter().filter(|(r, _)| under(r, now));
    let newest = earlier().map(|(_, (generation, _))| *generation).max()?;
    let mut at = earlier().filter(|(_, (generation, _))| *generation == newest);
    let ((revision, (generation, word)), None) = (at.next()?, at.next()) else {
        return None;
    };
    let judged = Judged::from_result(revision.clone(), word.clone()?);
    Carried::of(judged, *generation, now)
}

/// `f`'s carried judgment, against every judge issuance the flow knows
/// (`judges`, remembered). Every other revision's issuance GitHub shows
/// joins them first, whether or not it may carry, so a comment since
/// edited or deleted can't bring an older word back, of its own revision
/// or of another. Then none once any issuance of `f`'s head under its base
/// is known, under any description and a tombstone included, since a judge
/// read the head itself (one GitHub shows keeps the decision's read from
/// carrying any: [`super::read`]); and none for an R2 change, which lands
/// only on a judgment of its own. Otherwise the newest judgment the flow
/// knows under the base and description ([`newest`]), only while it's still
/// of the revision the carry rule compared the head with.
pub(super) fn resolve(f: &mut Facts, judges: &mut JudgeIssuance) {
    for (revision, (generation, word)) in &f.other_judgments {
        super::state::issuance(judges, revision, Some(*generation), word.clone());
    }
    let Some(compared) = f.carried.take() else {
        return;
    };
    let now = &f.revision;
    if judges
        .keys()
        .any(|r| r.head == now.head && r.base == now.base)
        || f.classified.class == Class::R2
    {
        return;
    }
    f.carried = newest(judges, now).filter(|c| c.judged.revision == compared.judged.revision);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Commit, Parent};
    use conary_core::policy::Touched;

    fn commit(sha: &str, parents: &[&str]) -> Commit {
        Commit {
            sha: sha.into(),
            parents: parents
                .iter()
                .map(|p| Parent { sha: (*p).into() })
                .collect(),
            committer: None,
            commit: None,
        }
    }

    /// The head's line, as GitHub compares it with its base: `commits`,
    /// each a sha and its parents.
    fn compared(commits: &[(&str, &[&str])], complete: bool) -> History {
        History {
            commits: commits.iter().map(|(sha, of)| commit(sha, of)).collect(),
            complete,
        }
    }

    #[test]
    fn only_merges_of_the_base_on_the_judged_head_keep_its_line() {
        // `j` on base commit `o`, then the base merged in, once and again;
        // the base's side in either order of the merge's parents.
        let merged_once = [("j", &["o"][..]), ("m", &["j", "b1"])];
        let merged_twice = [
            ("j", &["o"][..]),
            ("m1", &["b1", "j"]),
            ("m2", &["m1", "b2"]),
        ];
        // An earlier commit of the line, before `j`, is the judged head's.
        let longer = [("i", &["o"][..]), ("j", &["i"]), ("m", &["j", "b1"])];
        for line in [&merged_once[..], &merged_twice, &longer] {
            assert_eq!(merged(&compared(line, true), "j"), Ok(()));
        }
        // The judged head itself, unmoved, is its own line.
        assert_eq!(merged(&compared(&[("j", &["o"])], true), "j"), Ok(()));
        for (why, line) in [
            (
                "a commit of its own",
                vec![("j", &["o"][..]), ("k", &["j"])],
            ),
            (
                "a commit of its own under a merge",
                vec![("j", &["o"][..]), ("k", &["j"]), ("m", &["k", "b1"])],
            ),
            (
                "a merge of another branch",
                vec![("j", &["o"][..]), ("x", &["o"]), ("m", &["j", "x"])],
            ),
            (
                "a merge of three parents",
                vec![("j", &["o"][..]), ("m", &["j", "b1", "b2"])],
            ),
            (
                "a merge of nothing in the line",
                vec![("j", &["o"][..]), ("m", &["b1", "b2"])],
            ),
            ("a rebase", vec![("j2", &["b1"][..]), ("m", &["j2", "b2"])]),
        ] {
            assert!(merged(&compared(&line, true), "j").is_err(), "{why}");
        }
        // A comparison cut short can't say what else is in the line.
        assert!(merged(&compared(&merged_once, false), "j").is_err());
    }

    fn files(paths: &[&str], cut: bool) -> Paths {
        Paths {
            files: paths
                .iter()
                .map(|p| Touched {
                    path: (*p).into(),
                    from: None,
                })
                .collect(),
            cut,
        }
    }

    /// A section changing `a.rs`: one hunk adding a line.
    const A: &str = "diff --git a/a.rs b/a.rs\n\
        index 1111111..2222222 100644\n\
        --- a/a.rs\n\
        +++ b/a.rs\n\
        @@ -1,3 +1,4 @@ fn a() {\n \
        one\n\
        +two\n \
        three\n \
        four\n";

    #[test]
    fn a_diff_is_whole_only_with_every_file_and_every_hunk_line() {
        let binary = "diff --git a/i.png b/i.png\n\
            index 3333333..4444444 100644\n\
            Binary files a/i.png and b/i.png differ\n";
        let modes = "diff --git a/x b/x\nold mode 100644\nnew mode 100755\n";
        let renamed = "diff --git a/p b/q\nsimilarity index 100%\nrename from p\nrename to q\n";
        let no_newline = "diff --git a/n b/n\n\
            index 5555555..6666666 100644\n\
            --- a/n\n\
            +++ b/n\n\
            @@ -1 +1 @@\n\
            -old\n\
            \\ No newline at end of file\n\
            +new\n\
            \\ No newline at end of file\n";
        let new_file = "diff --git a/e b/e\nnew file mode 100644\nindex 0000000..e69de29\n";
        assert_eq!(whole("", &files(&[], false)), Ok(()));
        assert_eq!(whole(A, &files(&["a.rs"], false)), Ok(()));
        for diff in [binary, modes, renamed, no_newline, new_file] {
            let parsed = diff::parse(diff, &files(&["f"], false)).expect(diff);
            assert_eq!(parsed.len(), 1, "{diff}");
            assert_eq!(parsed[0].binary, diff == binary, "{diff}");
            assert_eq!(
                parsed[0].index.is_none(),
                [modes, renamed].contains(&diff),
                "{diff}"
            );
        }
        let both = format!("{A}{no_newline}");
        assert_eq!(whole(&both, &files(&["a.rs", "n"], false)), Ok(()));
        let cut_hunk = A.strip_suffix(" four\n").unwrap();
        let unnamed = A.replace("index 1111111..2222222 100644\n", "");
        let unnamed_binary = binary.replace("index 3333333..4444444 100644\n", "");
        let miscounted = A.replace("+1,4", "+1,5");
        let preamble = format!("note\n{A}");
        let stray = format!("{A}stray\n");
        for (why, diff, listed) in [
            ("a hunk cut short", cut_hunk, &["a.rs"][..]),
            ("no blobs named", &unnamed, &["a.rs"]),
            ("no blobs named for a binary", &unnamed_binary, &["i.png"]),
            ("a hunk counting more", &miscounted, &["a.rs"]),
            ("a file it doesn't hold", A, &["a.rs", "b.rs"]),
            ("text before its first section", &preamble, &["a.rs"]),
            ("a line no diff holds", &stray, &["a.rs"]),
            ("nothing for a file", "", &["a.rs"]),
        ] {
            assert!(whole(diff, &files(listed, false)).is_err(), "{why}");
        }
        // A file list GitHub cut short says nothing of the rest.
        assert!(whole(A, &files(&["a.rs"], true)).is_err());
    }
}
