//! Temporaries a write-then-rename left behind. A writer that puts a file
//! whole writes it under a name of its own beside it and renames it into
//! place; stopped in between (a restart is enough), the temporary stays.
//! Each holds a whole copy of what it was to replace, which can be what a
//! token reads, so it shouldn't outlive the file it was for.
//!
//! Only the writer knows its own temporaries' names, so each says which
//! names are its own, and nothing else is ever removed. It tells one a live
//! writer is putting in place right now apart from a leftover by its
//! directory's lock, when every writer of the directory takes it, or else
//! by age: a write-then-rename takes well under a second, so one [`STALE`]
//! old is no write in progress.

use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

/// How old a temporary is before it's taken for a leftover in a directory
/// some writer of which doesn't take its lock.
pub const STALE: Duration = Duration::from_secs(60 * 60);

/// Removes each file directly in `dir` whose name `own` says is one of its
/// writer's temporaries, last written more than `older_than` ago: zero
/// under a lock every writer of `dir` takes, [`STALE`] otherwise. The ones
/// it removed; one another sweep removed first isn't among them.
///
/// It's only upkeep beside what its caller is there to do, so it fails
/// nothing: a directory it can't read is left as it is, and an entry it
/// can't read or remove stays, the rest still swept.
pub fn sweep(dir: &Path, own: impl Fn(&str) -> bool, older_than: Duration) -> Vec<String> {
    sweep_with(dir, own, older_than, |path| fs::remove_file(path))
}

/// [`sweep`], removing each through `remove`.
fn sweep_with(
    dir: &Path,
    own: impl Fn(&str) -> bool,
    older_than: Duration,
    remove: impl Fn(&Path) -> io::Result<()>,
) -> Vec<String> {
    let now = SystemTime::now();
    let mut removed = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return removed;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !own(&name) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let old = meta
            .modified()
            .is_ok_and(|at| now.duration_since(at).is_ok_and(|age| age >= older_than));
        if meta.is_file() && old && remove(&entry.path()).is_ok() {
            removed.push(name);
        }
    }
    removed
}

/// Whether `name` is `prefix`, then `random` ASCII letters and digits, then
/// `suffix`: the name a temporary file maker gives with those three.
pub fn named(name: &str, prefix: &str, random: usize, suffix: &str) -> bool {
    name.strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix(suffix))
        .is_some_and(|middle| {
            middle.len() == random && middle.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{File, FileTimes};

    fn aged(path: &Path, by: Duration) {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(SystemTime::now() - by))
            .unwrap();
    }

    #[test]
    fn only_its_own_temporaries_old_enough_go() {
        let dir = tempfile::tempdir().unwrap();
        let own = |n: &str| named(n, ".tmp", 6, "");
        for name in [
            ".tmpAbC123",
            ".tmpOld999",
            ".tmpAbC12",
            ".tmpAbC1234",
            "events.json",
            ".tmp-x_y1",
        ] {
            fs::write(dir.path().join(name), "x").unwrap();
        }
        aged(
            &dir.path().join(".tmpOld999"),
            STALE + Duration::from_secs(60),
        );
        fs::create_dir(dir.path().join(".tmpDir123")).unwrap();
        // Under a lock every writer takes, any age.
        let mut removed = sweep(dir.path(), own, Duration::ZERO);
        removed.sort();
        assert_eq!(removed, [".tmpAbC123", ".tmpOld999"]);
        let mut left: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                ".tmp-x_y1",
                ".tmpAbC12",
                ".tmpAbC1234",
                ".tmpDir123",
                "events.json"
            ]
        );
    }

    #[test]
    fn a_temporary_younger_than_its_age_stays() {
        let dir = tempfile::tempdir().unwrap();
        let own = |n: &str| named(n, ".tmp", 6, "");
        fs::write(dir.path().join(".tmpNew123"), "x").unwrap();
        fs::write(dir.path().join(".tmpOld123"), "x").unwrap();
        aged(
            &dir.path().join(".tmpOld123"),
            STALE + Duration::from_secs(1),
        );
        assert_eq!(sweep(dir.path(), own, STALE), [".tmpOld123"]);
        assert!(dir.path().join(".tmpNew123").exists());
    }

    /// One it can't remove stays, and the rest are still swept; a
    /// directory it can't read is no sweep and no error.
    #[test]
    fn what_it_cant_remove_stays_and_the_rest_go() {
        let dir = tempfile::tempdir().unwrap();
        let own = |n: &str| named(n, ".tmp", 6, "");
        for name in [".tmpStuck1", ".tmpGone11", ".tmpGone22"] {
            fs::write(dir.path().join(name), "x").unwrap();
        }
        let mut removed = sweep_with(dir.path(), own, Duration::ZERO, |path| {
            if path.ends_with(".tmpStuck1") {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            } else {
                fs::remove_file(path)
            }
        });
        removed.sort();
        assert_eq!(removed, [".tmpGone11", ".tmpGone22"]);
        assert!(dir.path().join(".tmpStuck1").exists());
        assert!(sweep(&dir.path().join("missing"), own, Duration::ZERO).is_empty());
    }
}
