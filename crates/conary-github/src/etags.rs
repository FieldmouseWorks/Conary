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
//! Nothing of an answer is written outside it.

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

    /// The cache in `dir`, made if it's missing, its reader's alone, with
    /// entries unused for two weeks dropped.
    fn at(dir: PathBuf) -> io::Result<Self> {
        DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        // Made by something else, or before: it's this reader's alone now.
        fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
        let etags = Self { dir };
        // Only upkeep: what can't be swept stays.
        etags.sweep();
        Ok(etags)
    }

    /// Drops the entries no read has used for two weeks, and a put's
    /// temporary its writer was stopped before renaming, an hour old: no
    /// lock covers the store's writers, so a younger one may be being put
    /// in place right now ([`conary_core::leftover`]). A store kept open for
    /// long, as conaryd's is, is swept again at each pass. It's only
    /// upkeep, so it fails nothing: what it can't read or remove stays.
    pub fn sweep(&self) {
        let dir = &self.dir;
        conary_core::leftover::sweep(dir, is_temporary, conary_core::leftover::STALE);
        let now = SystemTime::now();
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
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
        let (prefix, random, suffix) = TEMPORARY;
        let mut tmp = tempfile::Builder::new()
            .prefix(prefix)
            .rand_bytes(random)
            .suffix(suffix)
            .tempfile_in(&self.dir)?;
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
        // Nothing left behind but the one entry.
        assert_eq!(fs::read_dir(dir.path().join(DIR)).unwrap().count(), 1);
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

    #[test]
    fn a_put_stopped_before_its_rename_leaves_a_temporary_swept_an_hour_on() {
        let dir = tempfile::tempdir().unwrap();
        let etags = Etags::flow(dir.path()).unwrap();
        etags.put("https://x/a", "\"1\"", b"1").unwrap();
        let (prefix, random, suffix) = TEMPORARY;
        let left = tempfile::Builder::new()
            .prefix(prefix)
            .rand_bytes(random)
            .suffix(suffix)
            .tempfile_in(&etags.dir)
            .unwrap()
            .keep()
            .unwrap()
            .1;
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
