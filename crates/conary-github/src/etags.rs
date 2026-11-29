//! GitHub's answers to a reader's reads, kept with the ETag each came with:
//! the ledger writer's beside the ledger, and the flow's in its own data
//! directory, each store apart. A read sends the ETag back, and GitHub
//! answers 304, at no cost to the primary rate limit, when nothing changed:
//! so a sync or a pass that finds nothing new costs almost none of the quota
//! every automation on the box shares. A kept body is used only on that
//! 304. It's only a cache: an entry that can't be read, or whose ETag or
//! body is corrupt, is a miss and asked for again, and losing it all costs
//! calls.
//!
//! The answers are of whatever the token can read, private repositories
//! included, so the directory is its reader's alone (mode 0700, made so if
//! it isn't), though the ledger beside the writer's is everyone's to read.
//! Nothing of an answer is written outside it. A store that can't be made,
//! or made its reader's alone, isn't used: its reader asks every read in
//! full instead ([`kept`]), as a cache never stops what it serves.
//!
//! Each store says it's a cache, as the cache-directory convention has it
//! ([`TAG`]), so a backup that honours the convention leaves it out.

use std::fs::{self, DirBuilder, File, FileTimes, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sha1::{Digest, Sha1};

const DIR: &str = "etags";

/// The flow's store, in its data directory: apart from the ledger writer's
/// even when both directories are one.
const FLOW_DIR: &str = "flow-etags";

/// The store `opened` gave, or none when it couldn't be made or made its
/// reader's alone: `by` then asks every read in full, and says so once on
/// stderr, naming the cause by its kind alone, never a path or what's in
/// one.
pub fn kept(opened: io::Result<Etags>, by: &str) -> Option<Etags> {
    match opened {
        Ok(etags) => Some(etags),
        Err(e) => {
            eprintln!(
                "{by}: GitHub's answers aren't kept ({:?}): every read is asked in full",
                e.kind()
            );
            None
        }
    }
}

/// The cache-directory tag (<https://bford.info/cachedir/>), which a backup
/// that honours the convention leaves the directory out for. No entry's
/// name, a hash in hex, is it.
const TAG: &str = "CACHEDIR.TAG";

/// The tag's first line, the convention's signature, and what it says of
/// itself after.
const TAGGED: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
# This file is a cache directory tag created by conary: GitHub's answers,\n\
# kept to ask on condition, all asked for again if lost.\n\
# For information about cache directory tags, see https://bford.info/cachedir/\n";

/// An entry no read has used for this long goes: a head's checks and
/// statuses, once its PR has closed, are never asked about again.
const KEEP: Duration = Duration::from_secs(14 * 24 * 3600);

/// A store's directory. Clones are the same store: everything is in its
/// files, each put whole by a rename, so readers and writers at once, in
/// one process or many, share it.
#[derive(Clone)]
pub struct Etags {
    dir: PathBuf,
}

impl Etags {
    /// The ledger writer's cache in the ledger's directory `ledger`.
    pub fn open(ledger: &Path) -> io::Result<Self> {
        Self::at(ledger.join(DIR))
    }

    /// The flow's cache in its data directory `data`, conaryd's and
    /// `cn flow`'s alike.
    pub fn flow(data: &Path) -> io::Result<Self> {
        Self::at(data.join(FLOW_DIR))
    }

    /// The cache in `dir`, made if it's missing, its reader's alone,
    /// tagged as a cache ([`TAG`]), with entries unused for two weeks
    /// dropped. An error when it can't be: then it's not to be used.
    fn at(dir: PathBuf) -> io::Result<Self> {
        DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        // Made by something else, or before, with a wider mode: it's this
        // reader's alone now. One that's already so is left as it is, whoever
        // owns it.
        if fs::metadata(&dir)?.permissions().mode() & 0o777 != 0o700 {
            fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
        }
        let etags = Self { dir };
        etags.tag()?;
        // Only upkeep: what can't be swept stays.
        etags.sweep();
        Ok(etags)
    }

    /// Puts the cache-directory tag in the store, unless one is there,
    /// which stays as it is: written whole and renamed into place, never
    /// over another's.
    fn tag(&self) -> io::Result<()> {
        let path = self.dir.join(TAG);
        if path.exists() {
            return Ok(());
        }
        let mut tmp = self.temporary()?;
        tmp.write_all(TAGGED.as_bytes())?;
        tmp.as_file().sync_all()?;
        match tmp.persist_noclobber(&path) {
            Ok(_) => Ok(()),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e.error),
        }
    }

    /// A temporary file in the store, to write one whole under before it's
    /// renamed into place.
    fn temporary(&self) -> io::Result<tempfile::NamedTempFile> {
        let (prefix, random, suffix) = TEMPORARY;
        tempfile::Builder::new()
            .prefix(prefix)
            .rand_bytes(random)
            .suffix(suffix)
            .tempfile_in(&self.dir)
    }

    /// Drops the entries no read has used for two weeks (never the store's
    /// tag), and a temporary its writer was stopped before renaming, an hour
    /// old: no lock covers the store's writers, so a younger one may be
    /// being put in place right now ([`conary_core::leftover`]). A store kept
    /// open for long, as conaryd's is, is swept again at each pass. It's
    /// only upkeep, so it fails nothing: what it can't read or remove stays.
    pub fn sweep(&self) {
        let dir = &self.dir;
        conary_core::leftover::sweep(dir, is_temporary, conary_core::leftover::STALE);
        let now = SystemTime::now();
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            // The store's tag is no entry: it's never read, so never used.
            if entry.file_name() == TAG {
                continue;
            }
            let stale = entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > KEEP));
            if stale {
                _ = fs::remove_file(entry.path());
            }
        }
    }

    fn path(&self, url: &str) -> PathBuf {
        let name: String = Sha1::digest(url.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        self.dir.join(name)
    }

    /// The ETag and body kept for `url`, if any. Reading it counts as using
    /// it, so it stays as long as it's read. An entry whose ETag couldn't be
    /// sent back is none.
    pub fn get(&self, url: &str) -> Option<(String, Vec<u8>)> {
        let path = self.path(url);
        let text = fs::read(&path).ok()?;
        let at = text.iter().position(|&b| b == b'\n')?;
        let etag = String::from_utf8(text[..at].to_vec())
            .ok()
            .filter(|e| sendable(e))?;
        let body = text[at + 1..].to_vec();
        if let Ok(f) = File::options().write(true).open(&path) {
            _ = f.set_times(FileTimes::new().set_modified(SystemTime::now()));
        }
        Some((etag, body))
    }

    /// Keeps `body`, as `url` answered with `etag`, in place of what was.
    /// Each put writes a file of its own and renames it into place, so
    /// writers at once (a sync reading before the ledger's lock, and the
    /// writer holding it) never write into each other's, and the last
    /// rename wins whole.
    pub fn put(&self, url: &str, etag: &str, body: &[u8]) -> io::Result<()> {
        if !sendable(etag) {
            return Ok(());
        }
        let path = self.path(url);
        let mut tmp = self.temporary()?;
        let f = tmp.as_file_mut();
        f.write_all(etag.as_bytes())?;
        f.write_all(b"\n")?;
        f.write_all(body)?;
        f.sync_all()?;
        tmp.persist(&path).map(drop).map_err(|e| e.error)
    }
}

/// The prefix, random letters and digits, and suffix of a put's temporary:
/// no entry's name, a hash in hex, is one.
const TEMPORARY: (&str, usize, &str) = (".", 6, ".new");

/// Whether `name` is a put's temporary.
fn is_temporary(name: &str) -> bool {
    let (prefix, random, suffix) = TEMPORARY;
    conary_core::leftover::named(name, prefix, random, suffix)
}

/// Whether `etag` can go back as `If-None-Match`: one line of visible
/// characters, as GitHub gives them.
fn sendable(etag: &str) -> bool {
    !etag.is_empty() && etag.bytes().all(|b| (0x20..0x7f).contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_each_url_s_answer_to_itself() {
        let dir = tempfile::tempdir().unwrap();
        let etags = Etags::open(dir.path()).unwrap();
        assert_eq!(etags.get("https://x/a"), None);
        etags.put("https://x/a", "W/\"1\"", b"[1]").unwrap();
        etags.put("https://x/b", "W/\"2\"", b"[2]\n[3]").unwrap();
        assert_eq!(
            etags.get("https://x/a"),
            Some(("W/\"1\"".into(), b"[1]".to_vec()))
        );
        assert_eq!(
            etags.get("https://x/b"),
            Some(("W/\"2\"".into(), b"[2]\n[3]".to_vec()))
        );
        etags.put("https://x/a", "W/\"4\"", b"[4]").unwrap();
        assert_eq!(
            etags.get("https://x/a"),
            Some(("W/\"4\"".into(), b"[4]".to_vec()))
        );
    }

    // A sync reads GitHub before it takes the ledger's lock, so two writers
    // can keep the same answer at once: each put is whole, and none fails.
    #[test]
    fn writers_at_once_each_keep_a_whole_answer() {
        let dir = tempfile::tempdir().unwrap();
        let url = "https://x/pulls";
        std::thread::scope(|s| {
            for w in 0..8 {
                let etags = Etags::open(dir.path()).unwrap();
                s.spawn(move || {
                    for i in 0..200 {
                        let n = format!("{w}-{i}");
                        let body = n.repeat(500);
                        etags
                            .put(url, &format!("\"{n}\""), body.as_bytes())
                            .unwrap();
                    }
                });
            }
        });
        let etags = Etags::open(dir.path()).unwrap();
        let (etag, body) = etags.get(url).unwrap();
        let n = etag.trim_matches('"');
        assert_eq!(body, n.repeat(500).into_bytes());
        // Nothing left behind but the one entry, beside the store's tag.
        let mut left: Vec<_> = fs::read_dir(dir.path().join(DIR))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                TAG.to_owned(),
                etags
                    .path(url)
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned()
            ]
        );
    }

    #[test]
    fn a_corrupt_entry_is_a_miss_and_an_etag_that_cant_go_back_isnt_kept() {
        let dir = tempfile::tempdir().unwrap();
        let etags = Etags::open(dir.path()).unwrap();
        for (url, text) in [
            ("https://x/no-line", b"\"1\"".as_slice()),
            ("https://x/empty", b"\n[1]".as_slice()),
            ("https://x/control", b"\"1\x07\"\n[1]".as_slice()),
            ("https://x/not-utf8", b"\"\xff\"\n[1]".as_slice()),
        ] {
            fs::write(etags.path(url), text).unwrap();
            assert_eq!(etags.get(url), None, "{url}");
        }
        for etag in ["", "\"a\rb\"", "\"a\tb\"", "\"\u{e9}\""] {
            etags.put("https://x/put", etag, b"[1]").unwrap();
            assert_eq!(etags.get("https://x/put"), None, "{etag:?}");
        }
    }

    #[test]
    fn the_flows_store_is_apart_from_the_writers_even_in_one_directory() {
        let dir = tempfile::tempdir().unwrap();
        let writer = Etags::open(dir.path()).unwrap();
        let flow = Etags::flow(dir.path()).unwrap();
        writer.put("https://x/a", "\"w\"", b"w").unwrap();
        assert_eq!(flow.get("https://x/a"), None);
        assert_ne!(writer.dir, flow.dir);
        assert!(flow.dir.starts_with(dir.path()));
    }

    #[test]
    fn a_store_made_open_to_others_is_its_readers_alone_once_opened() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join(FLOW_DIR);
        fs::create_dir(&store).unwrap();
        fs::set_permissions(&store, Permissions::from_mode(0o755)).unwrap();
        Etags::flow(dir.path()).unwrap();
        let mode = fs::metadata(&store).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn a_store_kept_open_drops_what_no_read_has_used_when_swept() {
        let dir = tempfile::tempdir().unwrap();
        let etags = Etags::flow(dir.path()).unwrap();
        etags.put("https://x/old", "\"1\"", b"1").unwrap();
        let old = SystemTime::now() - KEEP - Duration::from_secs(60);
        File::options()
            .write(true)
            .open(etags.path("https://x/old"))
            .unwrap()
            .set_times(FileTimes::new().set_modified(old))
            .unwrap();
        etags.sweep();
        assert_eq!(etags.get("https://x/old"), None);
    }

    /// The cache-directory tag's place in a store, and its signature line.
    fn tag_of(store: &Path) -> PathBuf {
        store.join("CACHEDIR.TAG")
    }
    const SIGNED: &str = "Signature: 8a477f597d28d172789f06886806bc55";

    fn aged(path: &Path, by: Duration) {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(SystemTime::now() - by))
            .unwrap();
    }

    /// Both stores, opened on directories with nothing in them, say they're
    /// caches, so a backup that honours the convention leaves them out.
    #[test]
    fn a_store_opened_on_an_empty_directory_says_it_is_a_cache() {
        let dir = tempfile::tempdir().unwrap();
        for store in [
            Etags::open(dir.path()).unwrap(),
            Etags::flow(dir.path()).unwrap(),
        ] {
            let tag = fs::read_to_string(tag_of(&store.dir)).unwrap_or_default();
            assert_eq!(tag.lines().next(), Some(SIGNED), "{:?}", store.dir);
        }
    }

    /// The tag is no entry: no read uses it, but a sweep, at open or a
    /// pass's, leaves it, however long it's been since it was written.
    #[test]
    fn a_sweep_leaves_the_tag() {
        let dir = tempfile::tempdir().unwrap();
        let etags = Etags::open(dir.path()).unwrap();
        let tag = tag_of(&etags.dir);
        assert!(tag.exists(), "no tag");
        aged(&tag, KEEP + Duration::from_secs(60));
        etags.sweep();
        assert!(tag.exists(), "the sweep took the tag");
        Etags::open(dir.path()).unwrap();
        assert!(tag.exists(), "opening took the tag");
    }

    /// A store opened where a tag is already leaves it as it is, its words
    /// and its age.
    #[test]
    fn a_store_opened_where_the_tag_is_leaves_it_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join(DIR);
        fs::create_dir(&store).unwrap();
        let theirs = format!("{SIGNED}\n# kept by someone else\n");
        fs::write(tag_of(&store), &theirs).unwrap();
        aged(&tag_of(&store), KEEP + Duration::from_secs(60));
        let before = fs::metadata(tag_of(&store)).unwrap().modified().unwrap();
        Etags::open(dir.path()).unwrap();
        assert_eq!(
            fs::read_to_string(tag_of(&store)).ok().as_deref(),
            Some(theirs.as_str())
        );
        assert_eq!(
            fs::metadata(tag_of(&store)).unwrap().modified().unwrap(),
            before
        );
    }

    /// No URL's entry is the tag: an entry's name is its URL's hash, 40 hex
    /// digits.
    #[test]
    fn no_entry_is_named_as_the_tag() {
        let dir = tempfile::tempdir().unwrap();
        let etags = Etags::open(dir.path()).unwrap();
        for url in ["https://x/a", "CACHEDIR.TAG", "https://x/CACHEDIR.TAG", ""] {
            let path = etags.path(url);
            let name = path.file_name().unwrap().to_str().unwrap();
            assert_eq!(name.len(), 40, "{url}");
            assert!(name.bytes().all(|b| b.is_ascii_hexdigit()), "{url}");
            assert_ne!(path, tag_of(&etags.dir));
        }
    }

    /// A store already its reader's alone isn't changed: no chmod, so one
    /// another user owns, already so, would open as it is.
    #[test]
    fn a_store_already_its_readers_alone_is_left_as_it_is() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join(DIR);
        DirBuilder::new().mode(0o700).create(&store).unwrap();
        fs::set_permissions(&store, Permissions::from_mode(0o700)).unwrap();
        // The tag already there, so opening writes nothing in it either.
        fs::write(tag_of(&store), format!("{SIGNED}\n")).unwrap();
        let changed = |m: fs::Metadata| (m.ctime(), m.ctime_nsec());
        let before = changed(fs::metadata(&store).unwrap());
        std::thread::sleep(Duration::from_millis(20));
        Etags::open(dir.path()).unwrap();
        assert_eq!(changed(fs::metadata(&store).unwrap()), before, "chmod-ed");
    }

    /// A store that can't be made isn't used: its reader asks in full.
    #[test]
    fn a_store_that_cant_be_made_is_none() {
        let dir = tempfile::tempdir().unwrap();
        // Something else where the store would be.
        fs::write(dir.path().join(FLOW_DIR), "not a directory").unwrap();
        let opened = Etags::flow(dir.path());
        assert!(opened.is_err());
        assert!(kept(opened, "test").is_none());
        assert!(kept(Etags::open(dir.path()), "test").is_some());
    }

    #[test]
    fn a_put_stopped_before_its_rename_leaves_a_temporary_swept_an_hour_on() {
        let dir = tempfile::tempdir().unwrap();
        let etags = Etags::flow(dir.path()).unwrap();
        etags.put("https://x/a", "\"1\"", b"1").unwrap();
        let left = etags.temporary().unwrap().keep().unwrap().1;
        let name = left.file_name().unwrap().to_str().unwrap().to_owned();
        assert!(is_temporary(&name), "{name}");
        let young = etags.dir.join(".abc123.new");
        fs::write(&young, "x").unwrap();
        let old = SystemTime::now() - conary_core::leftover::STALE - Duration::from_secs(1);
        File::options()
            .write(true)
            .open(&left)
            .unwrap()
            .set_times(FileTimes::new().set_modified(old))
            .unwrap();
        etags.sweep();
        assert!(!left.exists(), "the leftover stayed");
        assert!(young.exists(), "a put in progress was swept");
        assert!(etags.get("https://x/a").is_some());
    }

    #[test]
    fn is_the_writer_s_alone() {
        let dir = tempfile::tempdir().unwrap();
        Etags::open(dir.path()).unwrap();
        let mode = fs::metadata(dir.path().join(DIR)).unwrap().permissions();
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
            0o700
        );
    }

    #[test]
    fn drops_what_no_read_has_used_in_two_weeks() {
        let dir = tempfile::tempdir().unwrap();
        let etags = Etags::open(dir.path()).unwrap();
        etags.put("https://x/old", "\"1\"", b"1").unwrap();
        etags.put("https://x/new", "\"2\"", b"2").unwrap();
        let old = SystemTime::now() - KEEP - Duration::from_secs(60);
        File::options()
            .write(true)
            .open(etags.path("https://x/old"))
            .unwrap()
            .set_times(FileTimes::new().set_modified(old))
            .unwrap();
        let etags = Etags::open(dir.path()).unwrap();
        assert_eq!(etags.get("https://x/old"), None);
        assert!(etags.get("https://x/new").is_some());
    }
}
