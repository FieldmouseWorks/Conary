use std::cell::RefCell;
use std::collections::HashMap;

use conary_core::ChangeId;
use conary_core::op::{Actor, ActorKind, Body, Repo};

use std::path::Path;

use super::*;

mod open_lock;
mod segments;

/// Refs as GitHub keeps them: each move a commit on the one before, kept in
/// `commits`. With `ledger` set, every read checks the ledger's lock is held;
/// with `fail` set, the next move fails before it's made; and with
/// `write_after_get` set, a whole write to that ledger runs just after the
/// next read of the ref.
#[derive(Default)]
struct Fake {
    refs: RefCell<HashMap<String, Kept>>,
    commits: RefCell<HashMap<String, Kept>>,
    commit_calls: RefCell<Vec<String>>,
    commit_err: RefCell<Option<ApiError>>,
    moves: RefCell<usize>,
    ledger: RefCell<Option<std::path::PathBuf>>,
    fail: RefCell<bool>,
    write_after_get: RefCell<Option<std::path::PathBuf>>,
}

impl Anchors for Fake {
    fn get(&self, _: &str, name: &str) -> Result<Option<Kept>, ApiError> {
        if let Some(dir) = &*self.ledger.borrow() {
            let lock = std::fs::OpenOptions::new()
                .write(true)
                .open(dir.join("lock"))
                .expect("the lock file is there before the anchor is read");
            assert!(
                lock.try_lock().is_err(),
                "the anchor was read without the ledger's lock"
            );
        }
        let kept = self.refs.borrow().get(name).cloned();
        if let Some(dir) = self.write_after_get.take() {
            write(&dir, self, &[100]).unwrap();
        }
        Ok(kept)
    }

    fn commit(&self, _: &str, sha: &str) -> Result<Kept, ApiError> {
        self.commit_calls.borrow_mut().push(sha.to_owned());
        if let Some(err) = self.commit_err.borrow_mut().take() {
            return Err(err);
        }
        self.commits.borrow().get(sha).cloned().ok_or_else(|| {
            ApiError::new(format!("no commit {sha}"))
                .with_cause(crate::api::ApiCause::HttpStatus(404))
        })
    }

    fn set(
        &self,
        _: &str,
        name: &str,
        parent: Option<&str>,
        message: &str,
    ) -> Result<String, ApiError> {
        if std::mem::take(&mut *self.fail.borrow_mut()) {
            return Err(ApiError::new("injected"));
        }
        let mut refs = self.refs.borrow_mut();
        if refs.get(name).map(|k| k.commit.as_str()) != parent {
            return Err(ApiError::new(format!("{name} isn't at {parent:?}")));
        }
        *self.moves.borrow_mut() += 1;
        let kept = Kept {
            commit: format!("{:040}", *self.moves.borrow()),
            message: message.into(),
            parents: parent.into_iter().map(str::to_owned).collect(),
        };
        self.commits
            .borrow_mut()
            .insert(kept.commit.clone(), kept.clone());
        let commit = kept.commit.clone();
        refs.insert(name.into(), kept);
        Ok(commit)
    }
}

const REPO: &str = "FieldmouseWorks/remi";

fn observe(store: &mut Store, pr: u64) {
    store
        .record(Body::Observe {
            change: ChangeId::new().unwrap(),
            repo: Repo {
                owner: "FieldmouseWorks".into(),
                name: "burrow".into(),
            },
            pr,
            author: Actor {
                kind: ActorKind::Person,
                login: "TusanHomichi".into(),
                id: None,
                session: None,
            },
        })
        .unwrap();
}

fn key_path(dir: &Path) -> std::path::PathBuf {
    dir.join("key")
}

/// One write: open against the anchor, record, publish.
fn write(dir: &Path, f: &Fake, prs: &[u64]) -> Result<(), AnchorError> {
    let key = log::load_signing_key(&key_path(dir))?;
    let mut a = open(dir, key, f, REPO)?;
    for &pr in prs {
        observe(&mut a.store, pr);
    }
    a.publish(f)
}

/// The anchor on GitHub, as the ledger's writer reads it.
fn remote(f: &Fake) -> Remote {
    parse(&f.refs.borrow()[REF]).unwrap()
}

#[test]
fn every_write_checks_the_anchor_on_github_and_moves_it_on() {
    let dir = tempfile::tempdir().unwrap();
    let f = Fake {
        ledger: RefCell::new(Some(dir.path().to_owned())),
        ..Fake::default()
    };
    // Not set up: no key, and no anchor to write against.
    assert!(matches!(
        write(dir.path(), &f, &[1]),
        Err(AnchorError::Log(LogError::NoKey(_)))
    ));
    let made = init(dir.path(), &key_path(dir.path()), &f, REPO).unwrap();
    assert_eq!(made.anchor, None);
    assert_eq!(*f.moves.borrow(), 1);
    // Set up again: nothing changes.
    assert_eq!(
        init(dir.path(), &key_path(dir.path()), &f, REPO).unwrap(),
        made
    );
    assert_eq!(*f.moves.borrow(), 1);

    write(dir.path(), &f, &[1, 2]).unwrap();
    write(dir.path(), &f, &[3]).unwrap();
    assert_eq!(*f.moves.borrow(), 3);
    let head = remote(&f).anchor.unwrap();
    assert_eq!(head.seq, 3);
    // Readers have the same anchor beside the log.
    assert_eq!(log::load_anchor(dir.path()).unwrap(), Some(head));
    assert_eq!(log::read_anchored(dir.path(), &made.key).unwrap().len(), 3);
    // A write that records nothing leaves it be.
    write(dir.path(), &f, &[]).unwrap();
    assert_eq!(*f.moves.borrow(), 3);
    // Anyone can verify, so it takes no lock.
    f.ledger.take();
    assert_eq!(verify(dir.path(), &made.key, &f, REPO).unwrap(), Some(head));
}

// Two writers open at once take the lock only for each write and each
// move: each reads what the other appended, and moves the anchor on from
// where the other left it, so no op or move is lost.
#[test]
fn writers_that_take_turns_keep_every_op_and_the_anchor_at_the_head() {
    crate::sim::unblocked(60, || {
        let dir = tempfile::tempdir().unwrap();
        let f = Fake {
            ledger: RefCell::new(Some(dir.path().to_owned())),
            ..Fake::default()
        };
        let made = init(dir.path(), &key_path(dir.path()), &f, REPO).unwrap();
        let writer = || {
            let key = log::load_signing_key(&key_path(dir.path())).unwrap();
            open(dir.path(), key, &f, REPO).unwrap()
        };
        let (mut a, mut b) = (writer(), writer());
        observe(&mut a.store, 1);
        observe(&mut b.store, 2);
        a.publish(&f).unwrap();
        observe(&mut b.store, 3);
        b.publish(&f).unwrap();
        observe(&mut a.store, 4);
        a.publish(&f).unwrap();
        // Nothing new: the ref already names the head.
        b.publish(&f).unwrap();

        let ops = log::read(dir.path(), &made.key, None).unwrap();
        let prs: Vec<u64> = ops
            .iter()
            .map(|o| match &o.op.body {
                Body::Observe { pr, .. } => *pr,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(prs, [1, 2, 3, 4]);
        let head = Anchor {
            seq: 4,
            op: ops[3].id,
        };
        assert_eq!(remote(&f).anchor, Some(head));
        assert_eq!(*f.moves.borrow(), 4);
        assert_eq!(log::load_anchor(dir.path()).unwrap(), Some(head));
        for w in [&a, &b] {
            assert_eq!(w.store.head(), Some(head));
        }
        f.ledger.take();
        assert_eq!(verify(dir.path(), &made.key, &f, REPO).unwrap(), Some(head));
    });
}

// A writer open since before another's move checks the ref against the
// newest check kept beside the log, not its own older one: a ref put back
// to where it stood when this writer opened is refused, as opening would.
#[test]
fn a_ref_put_back_behind_another_writers_move_is_refused() {
    crate::sim::unblocked(60, || {
        let dir = tempfile::tempdir().unwrap();
        let f = Fake::default();
        init(dir.path(), &key_path(dir.path()), &f, REPO).unwrap();
        let opened = f.refs.borrow()[REF].clone();
        let writer = || {
            let key = log::load_signing_key(&key_path(dir.path())).unwrap();
            open(dir.path(), key, &f, REPO).unwrap()
        };
        let (mut a, mut b) = (writer(), writer());
        observe(&mut b.store, 1);
        b.publish(&f).unwrap();
        // The ref is put back to where it stood when `a` opened.
        f.refs.borrow_mut().insert(REF.into(), opened);
        observe(&mut a.store, 2);
        assert!(matches!(a.publish(&f), Err(AnchorError::Lost(_))));
    });
}

/// A ledger after a publisher moved the ref and stopped before it kept the
/// copy: `acked` is the move the copy names, the ref is one past it.
struct Unkept {
    dir: tempfile::TempDir,
    f: Fake,
    acked: Kept,
    /// A writer open since before that move.
    earlier: Anchored,
}

impl Unkept {
    /// With `ops` published before that move, and with or without the commit
    /// in the copy (one kept before it was recorded has none).
    fn new(ops: &[u64], named: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let f = Fake::default();
        init(dir.path(), &key_path(dir.path()), &f, REPO).unwrap();
        write(dir.path(), &f, ops).unwrap();
        let acked = f.refs.borrow()[REF].clone();
        let key = log::load_signing_key(&key_path(dir.path())).unwrap();
        let earlier = open(dir.path(), key, &f, REPO).unwrap();
        let mut copy = std::fs::read_to_string(log::anchor_path(dir.path())).unwrap();
        if !named {
            copy = format!("{}\n", copy.trim_end().rsplit_once(' ').unwrap().0);
        }
        write(dir.path(), &f, &[50]).unwrap();
        std::fs::write(log::anchor_path(dir.path()), copy).unwrap();
        Self {
            dir,
            f,
            acked,
            earlier,
        }
    }

    fn open(&self) -> Result<Anchored, AnchorError> {
        let key = log::load_signing_key(&key_path(self.dir.path())).unwrap();
        open(self.dir.path(), key, &self.f, REPO)
    }

    fn put_back(&self) {
        let acked = self.acked.clone();
        self.f.refs.borrow_mut().insert(REF.into(), acked);
    }

    /// Whether `a` refuses to publish, leaving the ref where it was put back.
    fn refuses(&self, a: &mut Anchored) -> bool {
        observe(&mut a.store, 51);
        matches!(a.publish(&self.f), Err(AnchorError::Lost(_)))
            && self.f.refs.borrow()[REF] == self.acked
    }
}

/// The states a move can go unkept from: the ledger just set up or with a
/// move before it, and the copy naming its commit or not.
const UNKEPT: [(&[u64], bool); 4] = [(&[], true), (&[1], true), (&[], false), (&[1], false)];

// A move that only GitHub had when a writer opened counts as checked from
// then on, for that writer and every other: the ref put back behind it is
// refused.
#[test]
fn a_ref_put_back_behind_what_an_open_saw_is_refused_to_the_writer_that_opened() {
    for (ops, named) in UNKEPT {
        let u = Unkept::new(ops, named);
        let mut a = u.open().unwrap();
        u.put_back();
        assert!(u.refuses(&mut a), "{ops:?}, named: {named}");
    }
}

#[test]
fn a_ref_put_back_behind_what_an_open_saw_is_refused_to_a_writer_open_before() {
    for (ops, named) in UNKEPT {
        let mut u = Unkept::new(ops, named);
        drop(u.open().unwrap());
        u.put_back();
        observe(&mut u.earlier.store, 51);
        assert!(
            matches!(u.earlier.publish(&u.f), Err(AnchorError::Lost(_))),
            "{ops:?}, named: {named}"
        );
        assert_eq!(u.f.refs.borrow()[REF], u.acked);
    }
}

#[test]
fn a_ref_put_back_behind_what_an_open_saw_is_refused_to_a_writer_opening_after() {
    for (ops, named) in UNKEPT {
        let u = Unkept::new(ops, named);
        drop(u.open().unwrap());
        u.put_back();
        assert!(
            matches!(u.open(), Err(AnchorError::Lost(_))),
            "{ops:?}, named: {named}"
        );
    }
}

// What publish checks is kept the same way, before its own move can fail.
#[test]
fn a_ref_put_back_behind_what_a_failed_publish_saw_is_refused() {
    for (ops, named) in UNKEPT {
        let mut u = Unkept::new(ops, named);
        observe(&mut u.earlier.store, 51);
        *u.f.fail.borrow_mut() = true;
        assert!(matches!(u.earlier.publish(&u.f), Err(AnchorError::Api(_))));
        u.put_back();
        assert!(
            matches!(u.earlier.publish(&u.f), Err(AnchorError::Lost(_))),
            "{ops:?}, named: {named}"
        );
        assert!(
            matches!(u.open(), Err(AnchorError::Lost(_))),
            "{ops:?}, named: {named}"
        );
        assert_eq!(u.f.refs.borrow()[REF], u.acked);
    }
}

#[test]
fn an_open_keeps_a_move_only_once_the_log_holds_it_and_only_when_its_new() {
    use std::os::unix::fs::MetadataExt;
    for (ops, named) in UNKEPT {
        let u = Unkept::new(ops, named);
        let path = log::anchor_path(u.dir.path());
        let log_file = log::log_path(u.dir.path());
        let whole = std::fs::read_to_string(&log_file).unwrap();
        let copy = std::fs::read(&path).unwrap();
        // Without the op the ref names, nothing is kept.
        let cut: String = whole.split_inclusive('\n').take(ops.len()).collect();
        std::fs::write(&log_file, cut).unwrap();
        assert!(matches!(
            u.open(),
            Err(AnchorError::Store(StoreError::Log(LogError::Unanchored(_))))
        ));
        assert_eq!(std::fs::read(&path).unwrap(), copy);

        std::fs::write(&log_file, whole).unwrap();
        drop(u.open().unwrap());
        let tip = u.f.refs.borrow()[REF].clone();
        assert_eq!(
            log::load_checked(u.dir.path()).unwrap(),
            log::Checked {
                anchor: parse(&tip).unwrap().anchor,
                at: Some(tip.commit),
            }
        );
        // Readers watch the file, so it's replaced only when there's news.
        let kept = std::fs::metadata(&path).unwrap().ino();
        drop(u.open().unwrap());
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), kept);
    }
}

// A copy kept before it named a commit may be past a ref put back, which
// can't be told: keeping the ref's commit doesn't lower what readers check.
#[test]
fn an_open_never_lowers_the_anchor_readers_check() {
    let u = Unkept::new(&[1], false);
    let newest = remote(&u.f).anchor.unwrap();
    std::fs::write(log::anchor_path(u.dir.path()), format!("{newest}\n")).unwrap();
    u.put_back();
    drop(u.open().unwrap());
    assert_eq!(log::load_anchor(u.dir.path()).unwrap(), Some(newest));
}

#[test]
fn a_log_that_lost_ops_or_its_anchor_is_refused() {
    let f = Fake::default();
    let dir = tempfile::tempdir().unwrap();
    let key = init(dir.path(), &key_path(dir.path()), &f, REPO)
        .unwrap()
        .key;
    write(dir.path(), &f, &[1, 2]).unwrap();
    let log_file = dir.path().join("ops.jsonl");
    let whole = std::fs::read(&log_file).unwrap();

    // The log removed and started over, the local anchor with it: the one
    // on GitHub still names op 2.
    std::fs::remove_file(&log_file).unwrap();
    std::fs::remove_file(dir.path().join("anchor")).unwrap();
    assert!(matches!(
        write(dir.path(), &f, &[1]),
        Err(AnchorError::Log(LogError::NoAnchor(_)))
    ));
    assert!(matches!(
        verify(dir.path(), &key, &f, REPO),
        Err(AnchorError::Log(LogError::Unanchored(_)))
    ));
    assert!(matches!(
        init(dir.path(), &key_path(dir.path()), &f, REPO),
        Err(AnchorError::Log(LogError::Unanchored(_)))
    ));

    // Its last op cut, the copy beside it intact.
    let head = remote(&f).anchor.unwrap();
    std::fs::write(dir.path().join("anchor"), format!("{head}\n")).unwrap();
    let cut = whole[..whole.len() - 1]
        .iter()
        .rposition(|&b| b == b'\n')
        .unwrap();
    std::fs::write(&log_file, &whole[..=cut]).unwrap();
    assert!(matches!(
        write(dir.path(), &f, &[]),
        Err(AnchorError::Store(StoreError::Log(LogError::Unanchored(_))))
    ));

    // Whole again, but the anchor on GitHub gone: not a new ledger, and
    // setting one up over it is refused too.
    std::fs::write(&log_file, &whole).unwrap();
    f.refs.borrow_mut().clear();
    assert!(matches!(
        write(dir.path(), &f, &[]),
        Err(AnchorError::Lost(_))
    ));
    assert!(matches!(
        verify(dir.path(), &key, &f, REPO),
        Err(AnchorError::Lost(_))
    ));
    assert!(matches!(
        init(dir.path(), &key_path(dir.path()), &f, REPO),
        Err(AnchorError::Lost(_))
    ));
    assert!(f.refs.borrow().is_empty());
}

#[test]
fn a_lost_key_or_directory_never_starts_another_ledger() {
    let f = Fake::default();
    let dir = tempfile::tempdir().unwrap();
    let first = init(dir.path(), &key_path(dir.path()), &f, REPO).unwrap();
    write(dir.path(), &f, &[1]).unwrap();
    let anchored = f.refs.borrow()[REF].clone();

    // The whole directory lost: setting up again needs the old key back.
    let fresh = tempfile::tempdir().unwrap();
    assert!(matches!(
        init(fresh.path(), &key_path(fresh.path()), &f, REPO),
        Err(AnchorError::Lost(why)) if why.contains("put its key back")
    ));
    assert!(!key_path(fresh.path()).exists());
    assert!(matches!(
        write(fresh.path(), &f, &[1]),
        Err(AnchorError::Log(LogError::NoKey(_)))
    ));
    // Another key, made by hand or on another machine: not this ledger's.
    std::fs::write(key_path(fresh.path()), [7u8; 32]).unwrap();
    assert!(matches!(
        init(fresh.path(), &key_path(fresh.path()), &f, REPO),
        Err(AnchorError::Lost(_))
    ));
    assert!(matches!(
        write(fresh.path(), &f, &[1]),
        Err(AnchorError::Lost(_))
    ));
    assert!(matches!(
        verify(
            dir.path(),
            &SigningKey::from_bytes(&[7; 32]).verifying_key(),
            &f,
            REPO
        ),
        Err(AnchorError::Lost(_))
    ));
    assert_eq!(f.refs.borrow()[REF], anchored);
    assert_eq!(remote(&f).key, first.key);
}

#[test]
fn a_set_up_or_write_that_stopped_partway_finishes_on_the_next_run() {
    let f = Fake::default();
    let dir = tempfile::tempdir().unwrap();
    // The key made, then the ref's creation failed.
    *f.fail.borrow_mut() = true;
    assert!(init(dir.path(), &key_path(dir.path()), &f, REPO).is_err());
    let key = log::load_signing_key(&key_path(dir.path())).unwrap();
    let made = init(dir.path(), &key_path(dir.path()), &f, REPO).unwrap();
    assert_eq!(made.key, key.verifying_key());

    // Ops written, then the anchor's move failed: the log holds the anchor
    // and more, so the next write takes it and moves the anchor past both.
    let mut a = open(dir.path(), key.clone(), &f, REPO).unwrap();
    observe(&mut a.store, 1);
    *f.fail.borrow_mut() = true;
    assert!(a.publish(&f).is_err());
    drop(a);
    assert_eq!(remote(&f).anchor, None);
    write(dir.path(), &f, &[2]).unwrap();
    assert_eq!(remote(&f).anchor.map(|a| a.seq), Some(2));
}

#[test]
fn a_refused_log_is_left_as_it_was() {
    let f = Fake::default();
    let dir = tempfile::tempdir().unwrap();
    init(dir.path(), &key_path(dir.path()), &f, REPO).unwrap();
    write(dir.path(), &f, &[1]).unwrap();
    // A torn last line, which a writer would cut, and no anchor on GitHub.
    let log_file = dir.path().join("ops.jsonl");
    let mut bytes = std::fs::read(&log_file).unwrap();
    bytes.extend_from_slice(b"{\"id\":\"");
    std::fs::write(&log_file, &bytes).unwrap();
    f.refs.borrow_mut().clear();
    assert!(write(dir.path(), &f, &[]).is_err());
    assert_eq!(std::fs::read(&log_file).unwrap(), bytes);
}

#[test]
fn an_anchor_commit_that_isnt_one_is_refused() {
    let f = Fake::default();
    let dir = tempfile::tempdir().unwrap();
    init(dir.path(), &key_path(dir.path()), &f, REPO).unwrap();
    for message in ["moved by hand", "key: 00\nanchor: none"] {
        f.refs.borrow_mut().insert(
            REF.into(),
            Kept {
                commit: "a".repeat(40),
                message: message.into(),
                parents: Vec::new(),
            },
        );
        assert!(matches!(
            write(dir.path(), &f, &[1]),
            Err(AnchorError::Lost(_))
        ));
    }
}

#[test]
fn an_anchor_moved_back_on_github_is_refused() {
    let f = Fake::default();
    let dir = tempfile::tempdir().unwrap();
    let key = init(dir.path(), &key_path(dir.path()), &f, REPO)
        .unwrap()
        .key;
    write(dir.path(), &f, &[1, 2]).unwrap();
    let log_file = dir.path().join("ops.jsonl");
    let whole = std::fs::read(&log_file).unwrap();
    let cut = whole[..whole.len() - 1]
        .iter()
        .rposition(|&b| b == b'\n')
        .unwrap();
    let one = Anchor {
        seq: 1,
        op: log::read(dir.path(), &key, None).unwrap()[0].id,
    };
    // The log cut to its first op, and a fast-forward on GitHub naming that
    // op, or none: the copy beside the log still names op 2.
    std::fs::write(&log_file, &whole[..=cut]).unwrap();
    for back in [Some(one), None] {
        let parent = f.refs.borrow()[REF].commit.clone();
        f.set(REPO, REF, Some(&parent), &message(&key, back))
            .unwrap();
        assert!(matches!(
            write(dir.path(), &f, &[]),
            Err(AnchorError::Lost(why)) if why.contains("went back")
        ));
        assert!(matches!(
            verify(dir.path(), &key, &f, REPO),
            Err(AnchorError::Lost(_))
        ));
        assert!(matches!(
            init(dir.path(), &key_path(dir.path()), &f, REPO),
            Err(AnchorError::Lost(_))
        ));
    }
    assert_eq!(std::fs::read(&log_file).unwrap(), &whole[..=cut]);
}

/// Puts the copy beside the log back to what it said before a write: a write
/// that moved the ref and stopped before it kept the copy.
fn stale_copy(dir: &Path, was: &str) {
    std::fs::write(dir.join("anchor"), was).unwrap();
}

#[test]
fn a_write_that_moved_the_ref_but_kept_no_copy_is_caught_up() {
    let f = Fake::default();
    let dir = tempfile::tempdir().unwrap();
    let key = init(dir.path(), &key_path(dir.path()), &f, REPO)
        .unwrap()
        .key;
    write(dir.path(), &f, &[1, 2]).unwrap();
    let was = std::fs::read_to_string(dir.path().join("anchor")).unwrap();
    write(dir.path(), &f, &[3]).unwrap();
    write(dir.path(), &f, &[4]).unwrap();
    stale_copy(dir.path(), &was);
    assert_eq!(
        verify(dir.path(), &key, &f, REPO).unwrap(),
        remote(&f).anchor
    );
    write(dir.path(), &f, &[5]).unwrap();
    assert_eq!(remote(&f).anchor.map(|a| a.seq), Some(5));
    assert_eq!(log::load_anchor(dir.path()).unwrap(), remote(&f).anchor);
    // So does setting up again with the copy stale, or gone.
    stale_copy(dir.path(), &was);
    init(dir.path(), &key_path(dir.path()), &f, REPO).unwrap();
    std::fs::remove_file(dir.path().join("anchor")).unwrap();
    init(dir.path(), &key_path(dir.path()), &f, REPO).unwrap();
    assert_eq!(log::load_anchor(dir.path()).unwrap(), remote(&f).anchor);

    // However far behind, every move since is checked and the copy caught up.
    for pr in 6..30 {
        write(dir.path(), &f, &[pr]).unwrap();
    }
    stale_copy(dir.path(), &was);
    write(dir.path(), &f, &[]).unwrap();
    assert_eq!(log::load_anchor(dir.path()).unwrap(), remote(&f).anchor);
}

/// A ledger whose ref moved to op 3 after the copy beside the log named op
/// 2: the log as it was at op 2, and the copy then.
struct Published {
    f: Fake,
    dir: tempfile::TempDir,
    key: VerifyingKey,
    two: Vec<u8>,
    was: String,
}

impl Published {
    fn new() -> Self {
        let f = Fake::default();
        let dir = tempfile::tempdir().unwrap();
        let key = init(dir.path(), &key_path(dir.path()), &f, REPO)
            .unwrap()
            .key;
        write(dir.path(), &f, &[1, 2]).unwrap();
        let two = std::fs::read(dir.path().join("ops.jsonl")).unwrap();
        let was = std::fs::read_to_string(dir.path().join("anchor")).unwrap();
        write(dir.path(), &f, &[3]).unwrap();
        stale_copy(dir.path(), &was);
        Self {
            f,
            dir,
            key,
            two,
            was,
        }
    }

    fn at_two(&self) -> Anchor {
        let words: Vec<&str> = self.was.split_whitespace().collect();
        format!("{} {}", words[0], words[1]).parse().unwrap()
    }

    /// The log put back to op 2 and taken on to op 5 with the ledger's own
    /// key, in place of the op 3 that was published.
    fn rewrite(&self) -> Option<Anchor> {
        std::fs::write(self.dir.path().join("ops.jsonl"), &self.two).unwrap();
        let signing = log::load_signing_key(&key_path(self.dir.path())).unwrap();
        let lock = Lock::take(self.dir.path()).unwrap();
        let mut store = Store::open(lock, signing, Some(self.at_two())).unwrap();
        for pr in [30, 40, 50] {
            observe(&mut store, pr);
        }
        store.head()
    }

    /// A fast-forward of the ref, by whoever can push to it.
    fn moved(&self, to: Option<Anchor>) {
        let parent = self.f.refs.borrow()[REF].commit.clone();
        self.f
            .set(REPO, REF, Some(&parent), &message(&self.key, to))
            .unwrap();
    }

    fn refused(&self, why: &str) {
        let (dir, f) = (self.dir.path(), &self.f);
        for (what, r) in [
            ("write", write(dir, f, &[])),
            ("verify", verify(dir, &self.key, f, REPO).map(|_| ())),
            ("init", init(dir, &key_path(dir), f, REPO).map(|_| ())),
        ] {
            assert!(
                matches!(
                    r,
                    Err(AnchorError::Log(LogError::Unanchored(_)))
                        | Err(AnchorError::Store(StoreError::Log(LogError::Unanchored(_))))
                        | Err(AnchorError::Lost(_))
                ),
                "{why}: {what} gave {r:?}"
            );
        }
    }
}

#[test]
fn a_history_that_drops_an_acknowledged_op_is_refused() {
    // The log cut back to op 2, and a fast-forward naming op 2 again: op 3
    // was published, so it's refused.
    let p = Published::new();
    std::fs::write(p.dir.path().join("ops.jsonl"), &p.two).unwrap();
    p.moved(Some(p.at_two()));
    p.refused("op 2 named again");

    // Op 3 rewritten and the log taken further, and the ref fast-forwarded
    // to it: the move naming the first op 3 is still in the ref's history,
    // and the log no longer holds it.
    let p = Published::new();
    let rewritten = p.rewrite();
    p.moved(rewritten);
    stale_copy(p.dir.path(), &p.was);
    p.refused("a longer history in place of op 3");
    let refused = |r: Result<(), AnchorError>| {
        assert!(
            matches!(r, Err(AnchorError::Log(LogError::Unanchored(_)))),
            "{r:?}"
        );
    };
    // Each on its own: a write with the copy stale, and with no copy, set
    // up again or verified, the whole history checked.
    refused(write(p.dir.path(), &p.f, &[]));
    std::fs::remove_file(p.dir.path().join("anchor")).unwrap();
    refused(init(p.dir.path(), &key_path(p.dir.path()), &p.f, REPO).map(|_| ()));
    refused(verify(p.dir.path(), &p.key, &p.f, REPO).map(|_| ()));
}

#[test]
fn moves_that_name_the_copys_op_again_never_hide_a_later_one() {
    // Op 3 published, the copy still at op 2, and moves naming op 1 and then
    // op 2 again on top, with the log cut back to op 2: the walk goes on to
    // the commit the copy names, past the op it names.
    let p = Published::new();
    std::fs::write(p.dir.path().join("ops.jsonl"), &p.two).unwrap();
    let one = Anchor {
        seq: 1,
        op: log::read(p.dir.path(), &p.key, None).unwrap()[0].id,
    };
    p.moved(Some(one));
    p.moved(Some(p.at_two()));
    p.refused("op 1 then op 2 named again");
}

#[test]
fn init_and_verify_hold_against_a_copy_rewritten_with_the_log() {
    // Op 3 published; then the log cut back to op 2, a move naming op 2 on
    // top, and the copy rewritten to name that move, all from the box.
    let p = Published::new();
    std::fs::write(p.dir.path().join("ops.jsonl"), &p.two).unwrap();
    p.moved(Some(p.at_two()));
    let at = p.f.refs.borrow()[REF].commit.clone();
    std::fs::write(
        p.dir.path().join("anchor"),
        format!("{} {at}\n", p.at_two()),
    )
    .unwrap();
    // Neither takes anything from the box but the log.
    assert!(matches!(
        verify(p.dir.path(), &p.key, &p.f, REPO),
        Err(AnchorError::Lost(why)) if why.contains("went back")
    ));
    assert!(matches!(
        init(p.dir.path(), &key_path(p.dir.path()), &p.f, REPO),
        Err(AnchorError::Lost(why)) if why.contains("went back")
    ));
}

#[test]
fn an_anchor_that_merges_histories_is_refused() {
    // A commit naming op 2 with the moves for op 1 and op 3 as parents: its
    // first parent alone would hide that op 3 was published.
    let p = Published::new();
    std::fs::write(p.dir.path().join("ops.jsonl"), &p.two).unwrap();
    let three = p.f.refs.borrow()[REF].clone();
    let one = p.f.commits.borrow()[&three.parents[0]].parents[0].clone();
    for parents in [
        vec![one.clone(), three.commit.clone()],
        vec![three.commit.clone(), one],
    ] {
        let merge = Kept {
            commit: "m".repeat(40),
            message: message(&p.key, Some(p.at_two())),
            parents,
        };
        p.f.commits
            .borrow_mut()
            .insert(merge.commit.clone(), merge.clone());
        p.f.refs.borrow_mut().insert(REF.into(), merge);
        p.refused("a merge");
    }
    // At the commit the copy names, where the walk stops.
    let p = Published::new();
    let tip = p.f.refs.borrow()[REF].clone();
    p.f.commits
        .borrow_mut()
        .get_mut(&tip.parents[0])
        .unwrap()
        .parents
        .push("f".repeat(40));
    p.refused("a merge where the walk stops");
    // Further back in the history too.
    let p = Published::new();
    let tip = p.f.refs.borrow()[REF].clone();
    let mut merged = p.f.commits.borrow()[&tip.parents[0]].clone();
    merged.parents.push("f".repeat(40));
    p.f.commits
        .borrow_mut()
        .insert(merged.commit.clone(), merged);
    assert!(matches!(
        write(p.dir.path(), &p.f, &[]),
        Err(AnchorError::Lost(why)) if why.contains("merges 2 histories")
    ));
}

#[test]
fn verify_beside_a_writer_never_reports_a_false_loss() {
    let f = Fake::default();
    let dir = tempfile::tempdir().unwrap();
    let key = init(dir.path(), &key_path(dir.path()), &f, REPO)
        .unwrap()
        .key;
    write(dir.path(), &f, &[1]).unwrap();
    // A writer finishes a whole write just after verify reads the ref.
    *f.write_after_get.borrow_mut() = Some(dir.path().to_owned());
    let seen = verify(dir.path(), &key, &f, REPO).unwrap();
    assert_eq!(seen.map(|a| a.seq), Some(1));
    assert_eq!(remote(&f).anchor.map(|a| a.seq), Some(2));
}

#[test]
fn setting_up_again_puts_back_a_lost_or_wrong_public_key() {
    let f = Fake::default();
    let dir = tempfile::tempdir().unwrap();
    let key = init(dir.path(), &key_path(dir.path()), &f, REPO)
        .unwrap()
        .key;
    write(dir.path(), &f, &[1]).unwrap();
    let public = log::public_path(&key_path(dir.path()));
    let right = std::fs::read(&public).unwrap();
    let secret = std::fs::read(key_path(dir.path())).unwrap();
    for broken in [None, Some("00\n"), Some(&*"ab".repeat(32))] {
        match broken {
            None => std::fs::remove_file(&public).unwrap(),
            Some(text) => std::fs::write(&public, text).unwrap(),
        }
        init(dir.path(), &key_path(dir.path()), &f, REPO).unwrap();
        assert_eq!(std::fs::read(&public).unwrap(), right);
    }
    assert_eq!(std::fs::read(key_path(dir.path())).unwrap(), secret);
    assert_eq!(remote(&f).key, key);
    assert_eq!(log::read_anchored(dir.path(), &key).unwrap().len(), 1);
}

#[test]
fn stale_tip_behind_checked_seq_stops_without_walking_parents() {
    let f = Fake::default();
    let dir = tempfile::tempdir().unwrap();
    init(dir.path(), &key_path(dir.path()), &f, REPO).unwrap();
    write(dir.path(), &f, &[1]).unwrap();
    write(dir.path(), &f, &[2]).unwrap();
    let parent_sha = f.refs.borrow()[REF].commit.clone();
    write(dir.path(), &f, &[3]).unwrap();
    let checked_sha = f.refs.borrow()[REF].commit.clone();

    // Simulate a stale ref read returning an ancestor behind the checked anchor.
    let stale_tip = f.commits.borrow()[&parent_sha].clone();
    f.refs.borrow_mut().insert(REF.into(), stale_tip);
    f.commit_calls.borrow_mut().clear();

    assert!(matches!(
        write(dir.path(), &f, &[]),
        Err(AnchorError::Lost(why)) if why.contains("went back")
    ));
    // Only `checked.at` is consulted once to confirm its sequence; none of
    // `stale_tip`'s parents are walked.
    assert_eq!(*f.commit_calls.borrow(), vec![checked_sha]);
}

// `keep` can pair a newer `checked.anchor` with an older `checked.at` when
// upgrading a commit-less anchor copy; valid unkept descendants of `checked.at`
// whose sequences lie in `(seq(checked.at), checked.anchor.seq]` must still
// recover instead of being rejected as going back.
#[test]
fn keep_upgraded_anchor_recovers_unkept_descendants_below_anchor_seq() {
    let f = Fake::default();
    let dir = tempfile::tempdir().unwrap();
    let key = init(dir.path(), &key_path(dir.path()), &f, REPO)
        .unwrap()
        .key;
    let init_kept = f.refs.borrow()[REF].clone();
    write(dir.path(), &f, &[1]).unwrap();
    let at_one = f.refs.borrow()[REF].clone();
    write(dir.path(), &f, &[2]).unwrap();
    let op_two = remote(&f).anchor.unwrap();
    write(dir.path(), &f, &[3]).unwrap();
    let op_three = remote(&f).anchor.unwrap();
    write(dir.path(), &f, &[4]).unwrap();
    let op_four = remote(&f).anchor.unwrap();

    // Commit-less copy at op 4 opened against the ref back at op 1: `keep`
    // records `Checked { anchor: Some(op 4), at: Some(at_one.commit) }`.
    std::fs::write(log::anchor_path(dir.path()), format!("{op_four}\n")).unwrap();
    f.refs.borrow_mut().insert(REF.into(), at_one.clone());
    let signing = log::load_signing_key(&key_path(dir.path())).unwrap();
    drop(open(dir.path(), signing, &f, REPO).unwrap());
    assert_eq!(
        log::load_checked(dir.path()).unwrap(),
        log::Checked {
            anchor: Some(op_four),
            at: Some(at_one.commit.clone()),
        }
    );
    let upgraded_copy = std::fs::read_to_string(log::anchor_path(dir.path())).unwrap();

    // Unkept move advancing the ref from op 1 to op 2 (inside `(1, 4]`):
    // opening must walk to `at_one` and succeed without lowering `load_anchor`.
    let c2 = f
        .set(
            REPO,
            REF,
            Some(&at_one.commit),
            &message(&key, Some(op_two)),
        )
        .unwrap();
    let signing = log::load_signing_key(&key_path(dir.path())).unwrap();
    drop(open(dir.path(), signing, &f, REPO).unwrap());
    assert_eq!(log::load_anchor(dir.path()).unwrap(), Some(op_four));
    assert_eq!(
        log::load_checked(dir.path()).unwrap().at.as_deref(),
        Some(c2.as_str())
    );

    // Multi-step unkept advance from `at_one`: op 1 -> op 2 -> op 3 -> op 5
    // (walking through both op 3 and op 2 in `(1, 4]`).
    let c3 = f
        .set(REPO, REF, Some(&c2), &message(&key, Some(op_three)))
        .unwrap();
    let signing = log::load_signing_key(&key_path(dir.path())).unwrap();
    let mut a = open(dir.path(), signing, &f, REPO).unwrap();
    observe(&mut a.store, 5);
    let op_five = a.store.head().unwrap();
    drop(a);
    let c5 = f
        .set(REPO, REF, Some(&c3), &message(&key, Some(op_five)))
        .unwrap();
    stale_copy(dir.path(), &upgraded_copy);
    let signing = log::load_signing_key(&key_path(dir.path())).unwrap();
    drop(open(dir.path(), signing, &f, REPO).unwrap());
    assert_eq!(
        log::load_checked(dir.path()).unwrap(),
        log::Checked {
            anchor: Some(op_five),
            at: Some(c5),
        }
    );

    // Putting the ref behind `at_one` (to seq 0) is still refused as going back.
    stale_copy(dir.path(), &upgraded_copy);
    f.refs.borrow_mut().insert(REF.into(), init_kept);
    assert!(matches!(
        write(dir.path(), &f, &[]),
        Err(AnchorError::Lost(why)) if why.contains("went back")
    ));
}

#[test]
fn missing_checked_commit_is_lost_while_other_api_errors_propagate() {
    use crate::api::ApiCause;

    let f = Fake::default();
    let dir = tempfile::tempdir().unwrap();
    init(dir.path(), &key_path(dir.path()), &f, REPO).unwrap();
    write(dir.path(), &f, &[1]).unwrap();
    write(dir.path(), &f, &[2]).unwrap();
    let parent_sha = f.refs.borrow()[REF].commit.clone();
    write(dir.path(), &f, &[3]).unwrap();
    let checked_sha = f.refs.borrow()[REF].commit.clone();

    // Ref put back to an ancestor while the checked commit is missing (404,
    // e.g. force-push + GC or lagging replica).
    let stale_tip = f.commits.borrow()[&parent_sha].clone();
    f.refs.borrow_mut().insert(REF.into(), stale_tip);
    f.commits.borrow_mut().remove(&checked_sha);
    f.commit_calls.borrow_mut().clear();

    assert!(matches!(
        write(dir.path(), &f, &[]),
        Err(AnchorError::Lost(why)) if why.contains("never passed that commit")
    ));
    assert_eq!(*f.commit_calls.borrow(), vec![checked_sha.clone()]);

    // Malformed commit token in the local anchor file (GitHub HTTP 422).
    *f.commit_err.borrow_mut() =
        Some(ApiError::new("422 invalid sha").with_cause(ApiCause::HttpStatus(422)));
    assert!(matches!(
        write(dir.path(), &f, &[]),
        Err(AnchorError::Lost(why)) if why.contains("never passed that commit")
    ));

    // Transient/unavailable, rate-limit, and auth failures still propagate as
    // `AnchorError::Api`.
    *f.commit_err.borrow_mut() = Some(ApiError::unavailable(
        ApiCause::HttpStatus(503),
        "503 unavailable",
    ));
    assert!(matches!(
        write(dir.path(), &f, &[]),
        Err(AnchorError::Api(e)) if e.unavailable
    ));

    *f.commit_err.borrow_mut() = Some(ApiError::unavailable(
        ApiCause::PrimaryRateLimit(403),
        "rate limited",
    ));
    assert!(matches!(
        write(dir.path(), &f, &[]),
        Err(AnchorError::Api(e)) if e.limited()
    ));

    *f.commit_err.borrow_mut() =
        Some(ApiError::new("401 unauthorized").with_cause(ApiCause::HttpStatus(401)));
    assert!(matches!(
        write(dir.path(), &f, &[]),
        Err(AnchorError::Api(e)) if e.cause() == Some(&ApiCause::HttpStatus(401))
    ));
}
