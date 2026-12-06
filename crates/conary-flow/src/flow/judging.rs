//! What a judge is asked to judge on: every review thread and review body on
//! GitHub, which hold the review findings and a fix's answers to them, as
//! one digest that the flow and the judge producer
//! compute with the same helper on the same reads.
use std::collections::BTreeMap;

use super::jobs::{self, Purpose};
use super::persist::Result;
use super::{Basis, Record, ReviewThread, Revision, ThreadComment};
use crate::api::ApiError;
use conary_core::plugin::{Task, Trigger};

/// The sha256, in lowercase hex, of what a judge reads, all of it on GitHub:
/// every review thread, by id, with its comments as they read now; each of
/// `reviews`, the review bodies [`review_bodies`] keeps, by id, author and
/// text. Every finding the reviewer posts is one of these, and every answer
/// a fix gives is a reply on its finding's thread, so nothing outside GitHub
/// goes in: whoever reads the same PR gets the same digest. A thread counts by its comments'
/// authors and text, never by whether it's resolved: resolving a thread
/// adds nothing a judge hasn't read, and a finding or answer added, edited
/// or removed is another discussion.
///
/// This is the id digest, the encoding's `version` 2, which the flow asks a
/// judge on: it names each author by the account's id, which a rename keeps,
/// so renaming an account or an App that took part asks for no new
/// judgment. An author GitHub gives no id for (a deleted account) is
/// `null`. [`Discussion`] still reads the login digest, which judgments
/// asked before the id digest carry.
pub fn judging_context(
    threads: &BTreeMap<String, ReviewThread>,
    reviews: &BTreeMap<u64, ThreadComment>,
) -> String {
    digest(Some(2), threads, reviews, |a| a.id)
}

/// The login digest, the encoding's version 1: [`judging_context`] with
/// each author by login, and no `version`. Judgments asked before the id
/// digest were asked on it, and its bytes stay what they were then, so such
/// a judgment still speaks for its revision while the discussion and every
/// login in it are unchanged.
fn by_login(
    threads: &BTreeMap<String, ReviewThread>,
    reviews: &BTreeMap<u64, ThreadComment>,
) -> String {
    digest(None, threads, reviews, |a| a.login.as_str())
}

/// The sha256 of the discussion's JSON, each author as `author` names it,
/// with `version` first when there is one.
fn digest<'a, A: serde::Serialize>(
    version: Option<u32>,
    threads: &'a BTreeMap<String, ReviewThread>,
    reviews: &'a BTreeMap<u64, ThreadComment>,
    author: impl Fn(&'a crate::api::User) -> A,
) -> String {
    // Structs, not maps: the key order is fixed by these declarations, never
    // by a JSON library's map feature.
    #[derive(serde::Serialize)]
    struct Context<'a, A> {
        #[serde(skip_serializing_if = "Option::is_none")]
        version: Option<u32>,
        threads: Vec<Thread<'a, A>>,
        reviews: Vec<Body<'a, A>>,
    }
    #[derive(serde::Serialize)]
    struct Body<'a, A> {
        id: u64,
        author: Option<A>,
        body: &'a str,
    }
    #[derive(serde::Serialize)]
    struct Thread<'a, A> {
        id: &'a str,
        comments: Vec<Comment<'a, A>>,
    }
    #[derive(serde::Serialize)]
    struct Comment<'a, A> {
        author: Option<A>,
        body: &'a str,
    }
    let threads = threads
        .iter()
        .map(|(id, t)| Thread {
            id,
            comments: t
                .comments
                .iter()
                .map(|c| Comment {
                    author: c.author.as_ref().map(&author),
                    body: &c.body,
                })
                .collect(),
        })
        .collect();
    let reviews = reviews
        .iter()
        .map(|(id, r)| Body {
            id: *id,
            author: r.author.as_ref().map(&author),
            body: &r.body,
        })
        .collect();
    let context = Context {
        version,
        threads,
        reviews,
    };
    super::evidence::receipt_digest(&serde_json::to_vec(&context).expect("a discussion is JSON"))
}

/// A PR's discussion, as a judge reads it, in each form a judgment's
/// `context` may digest it: the id digest ([`judging_context`]), which the
/// flow asks a judge on, and the login digest, which a judgment asked
/// before it was asked on. A sealed context matches only the form it was
/// sealed in: the id digest's JSON has a `version` and the login digest's
/// none, so the two never serialize to the same bytes, even when every
/// author is a deleted account. The login digest stops mattering for a PR
/// once its head moves, since a judgment speaks for its own revision alone
/// and a new one is asked on the id digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discussion {
    context: String,
    by_login: String,
}
impl Discussion {
    /// `threads` and `reviews`, the bodies [`review_bodies`] keeps, in both
    /// forms.
    pub fn new(
        threads: &BTreeMap<String, ReviewThread>,
        reviews: &BTreeMap<u64, ThreadComment>,
    ) -> Self {
        Self {
            context: judging_context(threads, reviews),
            by_login: by_login(threads, reviews),
        }
    }
    /// PR `pr`'s discussion over a fresh read of GitHub: its review threads
    /// and its reviews' bodies, the two things the flow reads.
    pub fn read(
        source: &dyn super::Read,
        repo: &str,
        pr: u64,
    ) -> std::result::Result<Self, ApiError> {
        let threads = source.snapshot(repo, pr)?.threads;
        let reviews = review_bodies(&source.reviews(repo, pr)?);
        Ok(Self::new(&threads, &reviews))
    }
    /// The [`judging_context`] a judge is asked on now.
    pub fn context(&self) -> &str {
        &self.context
    }
    /// Whether `context` digests this discussion: as the id digest, or as
    /// the login digest a judgment or request from before it carries.
    pub fn digests(&self, context: &str) -> bool {
        context == self.context || context == self.by_login
    }
    /// The login digest, which only a judgment asked before the id digest
    /// carries: for tests that seal one.
    #[cfg(test)]
    pub(crate) fn by_login(&self) -> &str {
        &self.by_login
    }
}

/// PR `pr`'s [`judging_context`] over a fresh read of GitHub: its review
/// threads and its reviews' bodies. A judge producer checks a request's
/// `context` with [`Discussion::digests`], which also takes a request asked
/// on the login digest before the flow asked on the id digest; the flow
/// reads the same two things.
pub fn read_judging_context(
    source: &dyn super::Read,
    repo: &str,
    pr: u64,
) -> std::result::Result<String, ApiError> {
    Ok(Discussion::read(source, repo, pr)?.context)
}

/// The review bodies a judge reads, by review id: every submitted review
/// whose body says something, findings and answers included. An approval is
/// a person's permission, not discussion: counting it would make the owner's
/// own release of an owner verdict ask for another judgment. A self-authored
/// PR's validated `conary-owner:v1` COMMENTED review (exact canonical marker
/// matching its `commit_id`, by a `User` account, with no extra text or
/// fields) is permission too, not discussion. A pending review isn't
/// published yet.
pub fn review_bodies(records: &[crate::api::Review]) -> BTreeMap<u64, ThreadComment> {
    records
        .iter()
        .filter(|r| {
            !matches!(r.state.as_deref(), Some("APPROVED" | "PENDING"))
                && r.body
                    .as_deref()
                    .is_some_and(|b| !b.trim().is_empty() && !is_pure_owner_approval(r, b))
        })
        .filter_map(|r| {
            Some((
                r.id?,
                ThreadComment {
                    author: r.user.clone(),
                    body: r.body.clone()?,
                },
            ))
        })
        .collect()
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerApprovalPayload {
    repo: String,
    pr: u64,
    revision: Revision,
}

fn is_lower_hex(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_ref_name(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
}

fn is_pure_owner_approval(review: &crate::api::Review, body: &str) -> bool {
    if review.state.as_deref() != Some("COMMENTED")
        || review.user.as_ref().map(|u| u.kind.as_str()) != Some("User")
    {
        return false;
    }
    let trimmed = body.trim();
    if trimmed.contains('\n') {
        return false;
    }
    let Some(inner) = trimmed
        .strip_prefix("<!-- conary-owner:v1 ")
        .and_then(|rest| rest.strip_suffix(" -->"))
    else {
        return false;
    };
    let Ok(payload) = serde_json::from_str::<OwnerApprovalPayload>(inner) else {
        return false;
    };
    let Ok(repo) = payload.repo.parse::<conary_core::op::Repo>() else {
        return false;
    };
    if payload.pr == 0
        || !is_lower_hex(&payload.revision.head)
        || !is_lower_hex(&payload.revision.description)
        || !is_ref_name(&payload.revision.base)
    {
        return false;
    }
    review.commit_id.as_deref() == Some(payload.revision.head.as_str())
        && trimmed == super::approval::owner_approval(&repo, payload.pr, &payload.revision)
}

/// What a judge job was asked to judge on, which the issuance answering it
/// seals: `None` for a request from before the flow said (an older
/// contract's, whose `context` is empty).
pub(super) fn asked(work: &jobs::Work) -> Result<Option<Basis>> {
    match invocation(&work.path)?.task {
        Task::Judge { context, .. } if context.is_empty() => Ok(None),
        Task::Judge { why, context, .. } => Ok(Some(Basis { why, context })),
        _ => Err("a judge job's invocation is not a judge".into()),
    }
}

/// The reasons a judge request carries: the decision's when it has any.
/// Otherwise only a judge already started on this head and base holds, as
/// `decide` keeps it owed, whatever the description now says: that judge's
/// own reasons, or `started` when it predates them. Never another head's or
/// base's.
pub(super) fn why(
    record: &Record,
    revision: &Revision,
    decided: &[Trigger],
) -> Result<Vec<Trigger>> {
    if !decided.is_empty() {
        return Ok(decided.to_vec());
    }
    let earlier = record
        .jobs
        .iter()
        .rev()
        .find(|w| {
            matches!(w.purpose, Purpose::Judge)
                && w.job.revision.head == revision.head
                && w.job.revision.base == revision.base
        })
        .ok_or("a judge needs a reason")?;
    match invocation(&earlier.path)?.task {
        Task::Judge { why, .. } if why.is_empty() => Ok(vec![Trigger::Started]),
        Task::Judge { why, .. } => Ok(why),
        _ => Err("a judge job's invocation is not a judge".into()),
    }
}

fn invocation(path: &std::path::Path) -> Result<jobs::Invocation> {
    jobs::invocation(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flow::{Job, JobState};
    use conary_core::plugin::Identity;

    fn revision(head: &str) -> Revision {
        Revision {
            head: head.into(),
            base: "base".into(),
            description: "d".into(),
        }
    }

    /// A record holding one judge job on `head`, asked for `asked`.
    fn judged(dir: &std::path::Path, head: &str, asked: Vec<Trigger>) -> Record {
        let path = dir.join("judge.request");
        let task = Task::Judge {
            repo: "o/r".into(),
            pr: 3,
            head: "1".repeat(40),
            against: "d".into(),
            author: Identity {
                engine: "e".into(),
                session: None,
            },
            reviewers: Default::default(),
            why: asked,
            context: "a".repeat(64),
        };
        std::fs::write(
            &path,
            serde_json::to_vec(&jobs::Invocation {
                executable: "plugin".into(),
                task,
                choice: None,
                deadline: 0,
                response_bytes: 1,
                wait_cap: None,
            })
            .unwrap(),
        )
        .unwrap();
        Record {
            jobs: vec![jobs::Work {
                purpose: Purpose::Judge,
                job: Job {
                    id: "3-1".into(),
                    revision: revision(head),
                    state: JobState::Done,
                    started: 0,
                    repeated: false,
                },
                path,
                deadline: 0,
                posted: false,
                recipes: Default::default(),
                tree: None,
                slotless: false,
                sized: None,
                wait_cap: None,
                handed: Vec::new(),
                sent: Default::default(),
            }],
            ..Record::default()
        }
    }

    /// An account `login` with id `id`: a `Bot` when its login is an App's.
    fn account(login: &str, id: u64) -> crate::api::User {
        crate::api::User {
            login: login.into(),
            id,
            kind: if login.ends_with("[bot]") {
                "Bot"
            } else {
                "User"
            }
            .into(),
        }
    }

    /// One thread, `T1`, with a comment by `commenter` and one by a deleted
    /// account, and one review body by `reviewer`.
    fn discussion(
        commenter: crate::api::User,
        reviewer: crate::api::User,
    ) -> (BTreeMap<String, ReviewThread>, BTreeMap<u64, ThreadComment>) {
        let threads = BTreeMap::from([(
            "T1".to_string(),
            ReviewThread {
                review: None,
                resolved: true,
                path: "a.rs".into(),
                line: Some(3),
                comments: vec![
                    ThreadComment {
                        author: Some(commenter),
                        body: "b".into(),
                    },
                    ThreadComment {
                        author: None,
                        body: "c".into(),
                    },
                ],
            },
        )]);
        let reviews = BTreeMap::from([(
            7,
            ThreadComment {
                author: Some(reviewer),
                body: "a finding".into(),
            },
        )]);
        (threads, reviews)
    }

    #[test]
    fn the_context_digest_is_of_the_documented_encoding() {
        let (threads, reviews) = discussion(account("someone", 11), account("reviewer[bot]", 12));
        let wire = concat!(
            r#"{"version":2,"threads":[{"id":"T1","comments":[{"author":11,"body":"b"},"#,
            r#"{"author":null,"body":"c"}]}],"#,
            r#""reviews":[{"id":7,"author":12,"body":"a finding"}]}"#
        );
        assert_eq!(
            judging_context(&threads, &reviews),
            super::super::evidence::receipt_digest(wire.as_bytes())
        );
        assert_eq!(
            judging_context(&BTreeMap::new(), &BTreeMap::new()),
            super::super::evidence::receipt_digest(br#"{"version":2,"threads":[],"reviews":[]}"#)
        );
    }

    /// The login digest's bytes are what judgments asked before the id
    /// digest sealed: frozen here, never derived from the code that computes
    /// them.
    #[test]
    fn the_login_digest_keeps_its_documented_encoding() {
        let (threads, reviews) = discussion(account("someone", 11), account("reviewer[bot]", 12));
        let wire = concat!(
            r#"{"threads":[{"id":"T1","comments":[{"author":"someone","body":"b"},"#,
            r#"{"author":null,"body":"c"}]}],"#,
            r#""reviews":[{"id":7,"author":"reviewer[bot]","body":"a finding"}]}"#
        );
        assert_eq!(
            by_login(&threads, &reviews),
            super::super::evidence::receipt_digest(wire.as_bytes())
        );
        assert_eq!(
            by_login(&BTreeMap::new(), &BTreeMap::new()),
            super::super::evidence::receipt_digest(br#"{"threads":[],"reviews":[]}"#)
        );
    }

    #[test]
    fn a_renamed_account_or_app_is_the_same_discussion_in_the_id_digest_alone() {
        let before = discussion(account("someone", 11), account("reviewer[bot]", 12));
        let by_id = judging_context(&before.0, &before.1);
        let by_name = by_login(&before.0, &before.1);
        // A person on a thread, and an App's bot in a review body, renamed:
        // each keeps its id.
        for after in [
            discussion(account("someone-else", 11), account("reviewer[bot]", 12)),
            discussion(account("someone", 11), account("renamed[bot]", 12)),
        ] {
            assert_eq!(judging_context(&after.0, &after.1), by_id);
            assert_ne!(by_login(&after.0, &after.1), by_name);
        }
        // Another account under the same login is another discussion in both.
        for other in [
            discussion(account("someone", 13), account("reviewer[bot]", 12)),
            discussion(account("someone", 11), account("reviewer[bot]", 14)),
        ] {
            assert_ne!(judging_context(&other.0, &other.1), by_id);
        }
    }

    #[test]
    fn a_context_digests_its_discussion_only_in_the_form_it_was_asked_in() {
        let (threads, reviews) = discussion(account("someone", 11), account("reviewer[bot]", 12));
        let now = Discussion::new(&threads, &reviews);
        assert_eq!(now.context(), judging_context(&threads, &reviews));
        assert!(now.digests(&judging_context(&threads, &reviews)));
        assert!(now.digests(&by_login(&threads, &reviews)));
        // Another discussion's, in either form, is not this one's.
        let mut edited = threads.clone();
        edited.get_mut("T1").unwrap().comments[0].body = "an edited b".into();
        assert!(!now.digests(&judging_context(&edited, &reviews)));
        assert!(!now.digests(&by_login(&edited, &reviews)));
        assert!(!now.digests(&"0".repeat(64)));
        // The forms never share bytes, even with no author to tell them
        // apart: a deleted account's comment, or no discussion at all.
        let ghost = BTreeMap::from([(
            7,
            ThreadComment {
                author: None,
                body: "a finding".into(),
            },
        )]);
        for (threads, reviews) in [(BTreeMap::new(), ghost), (BTreeMap::new(), BTreeMap::new())] {
            assert_ne!(
                judging_context(&threads, &reviews),
                by_login(&threads, &reviews)
            );
        }
    }

    #[test]
    fn a_review_body_counts_unless_it_is_an_approval_pending_or_blank() {
        let review = |id: u64, state: &str, body: &str| crate::api::Review {
            id: Some(id),
            state: Some(state.into()),
            user: Some(crate::api::User {
                login: "someone".into(),
                id: crate::sim::id("someone"),
                kind: "User".into(),
            }),
            body: Some(body.into()),
            commit_id: None,
            html_url: None,
            submitted_at: None,
        };
        let kept = review_bodies(&[
            review(1, "COMMENTED", "a finding"),
            review(2, "CHANGES_REQUESTED", "another"),
            review(3, "DISMISSED", "withdrawn, still read"),
            review(4, "APPROVED", "looks right"),
            review(5, "PENDING", "a draft"),
            review(6, "COMMENTED", "  \n"),
        ]);
        assert_eq!(kept.keys().copied().collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(
            kept[&1].author.as_ref().map(|a| a.login.as_str()),
            Some("someone")
        );
        assert_eq!(kept[&1].body, "a finding");
    }

    #[test]
    fn only_validated_canonical_self_approval_commented_reviews_are_excluded() {
        let repo: conary_core::op::Repo = "acme/widget".parse().unwrap();
        let rev = Revision {
            head: "a1b2c3d4e5f60708".into(),
            base: "main".into(),
            description: "0123456789abcdef".into(),
        };
        let valid_marker = super::super::approval::owner_approval(&repo, 7, &rev);
        let mk = |id: u64, kind: &str, commit: Option<&str>, body: String| crate::api::Review {
            id: Some(id),
            state: Some("COMMENTED".into()),
            user: Some(crate::api::User {
                login: "owner".into(),
                id: crate::sim::id("owner"),
                kind: kind.into(),
            }),
            body: Some(body),
            commit_id: commit.map(str::to_owned),
            html_url: None,
            submitted_at: None,
        };
        let kept = review_bodies(&[
            // Valid canonical marker on matching commit by User -> excluded.
            mk(1, "User", Some(&rev.head), valid_marker.clone()),
            // Arbitrary feedback wrapped in the comment prefix/suffix -> kept.
            mk(
                2,
                "User",
                Some(&rev.head),
                "<!-- conary-owner:v1 Please fix the bug on line 42 -->".into(),
            ),
            // Extra JSON field smuggled inside valid shape -> kept.
            mk(
                3,
                "User",
                Some(&rev.head),
                format!(
                    "<!-- conary-owner:v1 {{\"pr\":7,\"repo\":\"acme/widget\",\"revision\":{{\"base\":\"main\",\"description\":\"0123456789abcdef\",\"head\":\"{}\"}},\"note\":\"fix\"}} -->",
                    rev.head
                ),
            ),
            // Mismatched commit_id -> kept.
            mk(4, "User", Some("deadbeef"), valid_marker.clone()),
            // Bot account -> kept.
            mk(5, "Bot", Some(&rev.head), valid_marker.clone()),
            // Valid marker plus substantive second line -> kept.
            mk(
                6,
                "User",
                Some(&rev.head),
                format!("{valid_marker}\nPlease also fix the error handling."),
            ),
            // Prose stuffed into description field -> kept.
            mk(
                7,
                "User",
                Some(&rev.head),
                super::super::approval::owner_approval(
                    &repo,
                    7,
                    &Revision {
                        description: "please fix this".into(),
                        ..rev.clone()
                    },
                ),
            ),
        ]);
        assert_eq!(kept.keys().copied().collect::<Vec<_>>(), [2, 3, 4, 5, 6, 7]);
    }

    #[test]
    fn a_thread_counts_by_its_comments_never_by_whether_it_is_resolved() {
        let comment = |body: &str| ThreadComment {
            author: Some(crate::sim::user("someone")),
            body: body.into(),
        };
        let threads = |resolved, comments: Vec<ThreadComment>| {
            BTreeMap::from([(
                "T1".to_string(),
                ReviewThread {
                    review: None,
                    resolved,
                    comments,
                    ..ReviewThread::default()
                },
            )])
        };
        // In both forms: by id, and by login for a judgment asked before.
        let context = |t| {
            let reviews = BTreeMap::new();
            (judging_context(&t, &reviews), by_login(&t, &reviews))
        };
        let open = context(threads(false, vec![comment("a finding")]));
        // Resolving it adds nothing a judge hasn't read.
        assert_eq!(open, context(threads(true, vec![comment("a finding")])));
        // A new thread, an edited comment, an answer or another author is
        // another discussion.
        for other in [
            BTreeMap::new(),
            threads(false, vec![comment("an edited finding")]),
            threads(false, vec![comment("a finding"), comment("an answer")]),
            threads(
                false,
                vec![ThreadComment {
                    author: Some(crate::sim::user("another")),
                    body: "a finding".into(),
                }],
            ),
        ] {
            let other = context(other);
            assert_ne!(open.0, other.0);
            assert_ne!(open.1, other.1);
        }
    }

    #[test]
    fn a_judge_asked_again_carries_the_reasons_it_was_first_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let record = judged(dir.path(), "h", vec![Trigger::NoCi]);
        // The decision's own reasons win when it has any.
        assert_eq!(
            why(&record, &revision("h"), &[Trigger::Asked]).unwrap(),
            [Trigger::Asked]
        );
        // Only the earlier judge holds: its reasons, never an empty list.
        assert_eq!(why(&record, &revision("h"), &[]).unwrap(), [Trigger::NoCi]);
        // A new description on the same head and base keeps them.
        let described = Revision {
            description: "another".into(),
            ..revision("h")
        };
        assert_eq!(why(&record, &described, &[]).unwrap(), [Trigger::NoCi]);
        // Another head's or base's judge is no reason here.
        assert!(why(&record, &revision("other"), &[]).is_err());
        let rebased = Revision {
            base: "other".into(),
            ..revision("h")
        };
        assert!(why(&record, &rebased, &[]).is_err());
        assert!(why(&Record::default(), &revision("h"), &[]).is_err());
        // A judge from before v4 recorded no reasons: it was started.
        let record = judged(dir.path(), "h", vec![]);
        assert_eq!(
            why(&record, &revision("h"), &[]).unwrap(),
            [Trigger::Started]
        );
    }
}
