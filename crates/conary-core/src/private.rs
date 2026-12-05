//! Files a process keeps for itself alone: SQLite databases with their
//! sidecars, and lockfiles. Each is opened without following a symlink,
//! must be a regular file the current effective uid owns with one link,
//! and is kept at mode `0600`. The ledger index and the flow's database
//! both hold their files to this.

use std::fs::{self, File, Metadata, Permissions};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{Mode, OFlags};

/// A SQLite database's own file and its sidecars, by suffix.
pub const DB_SUFFIXES: [&str; 4] = ["", "-wal", "-shm", "-journal"];

/// `db`'s file with `suffix` (one of [`DB_SUFFIXES`]).
pub fn db_file(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// The current effective uid.
pub fn euid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// Whether a file with this metadata is one of this process's own: not a
/// symlink, a regular file, owned by `euid`, with one link. Its mode isn't
/// asked: [`tighten`] makes it `0600`.
pub fn is_own(is_symlink: bool, is_file: bool, uid: u32, nlink: u64, euid: u32) -> bool {
    !is_symlink && is_file && uid == euid && nlink == 1
}

/// [`is_own`] and no access for group or others.
pub fn is_private(
    is_symlink: bool,
    is_file: bool,
    uid: u32,
    nlink: u64,
    mode: u32,
    euid: u32,
) -> bool {
    is_own(is_symlink, is_file, uid, nlink, euid) && mode & 0o077 == 0
}

fn meta_is_own(meta: &Metadata, euid: u32) -> bool {
    is_own(
        meta.file_type().is_symlink(),
        meta.file_type().is_file(),
        meta.uid(),
        meta.nlink(),
        euid,
    )
}

/// Opens `path` for a lock, made `0600` if it's missing, refusing a
/// symlink, a FIFO or device (opened without blocking, never read), a file
/// another uid owns or one with another link. Its mode is made `0600`.
/// The caller takes the lock.
pub fn lock_file(path: &Path) -> io::Result<File> {
    let fd = rustix::fs::open(
        path,
        OFlags::WRONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(io::Error::from)?;
    let file = File::from(fd);
    let meta = file.metadata()?;
    if !meta_is_own(&meta, euid()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "lockfile {} must be a private regular file owned by the current user",
                path.display()
            ),
        ));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        file.set_permissions(Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

/// Creates `path` empty at mode `0600`, never following a symlink nor
/// replacing a file already there, so SQLite opens a file only this uid
/// can read (its sidecars take the same mode).
pub fn create_file(path: &Path) -> io::Result<()> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(io::Error::from)?;
    File::from(fd).sync_all()
}

/// Checks the database `db` and every sidecar of it there is, without
/// following a symlink: `Ok(false)` when `db` itself isn't there, an error
/// naming the file when one there isn't this uid's own ([`is_own`]), and
/// otherwise `Ok(true)`, each made `0600` if it was wider.
pub fn own_db_files(db: &Path) -> io::Result<bool> {
    let euid = euid();
    let mut exists = false;
    for suffix in DB_SUFFIXES {
        let path = db_file(db, suffix);
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if !meta_is_own(&meta, euid) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "{} must be a regular file owned by the current user (uid {euid}), \
                             with one link and no symlink",
                            path.display()
                        ),
                    ));
                }
                if meta.permissions().mode() & 0o077 != 0 {
                    fs::set_permissions(&path, Permissions::from_mode(0o600))?;
                }
                exists |= suffix.is_empty();
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(exists)
}

/// Makes `db` and each sidecar of it there is mode `0600`, leaving a
/// symlink or anything but a regular file alone.
pub fn tighten(db: &Path) -> io::Result<()> {
    for suffix in DB_SUFFIXES {
        let path = db_file(db, suffix);
        match fs::symlink_metadata(&path) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.file_type().is_file() => {
                if meta.permissions().mode() & 0o777 != 0o600 {
                    fs::set_permissions(&path, Permissions::from_mode(0o600))?;
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Which file is at `path`, if it's a regular one (never through a
/// symlink): its device and inode.
pub fn identity(path: &Path) -> Option<(u64, u64)> {
    fs::symlink_metadata(path)
        .ok()
        .filter(|m| !m.file_type().is_symlink() && m.file_type().is_file())
        .map(|m| (m.dev(), m.ino()))
}

/// Which file standard input refers to, if it's a regular file: its device
/// and inode. Used by flow workers to tell whether their launcher already
/// holds the `.running` flock on stdin.
pub fn stdin_identity() -> Option<(u64, u64)> {
    let stat = rustix::fs::fstat(io::stdin()).ok()?;
    if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::RegularFile {
        return None;
    }
    Some((stat.st_dev, stat.st_ino))
}

/// Reads up to the last `max_bytes` from standard error without disturbing its
/// file offset, when stderr is a readable regular file (such as the unnamed
/// tempfile attached by a flow worker launcher). Returns `None` if stderr is a
/// pipe, terminal, write-only file, or unreadable.
pub fn stderr_tail(max_bytes: usize) -> Option<Vec<u8>> {
    let stderr = io::stderr();
    let stat = rustix::fs::fstat(&stderr).ok()?;
    if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::RegularFile {
        return None;
    }
    let len = u64::try_from(stat.st_size).ok()?;
    if len == 0 || max_bytes == 0 {
        return Some(Vec::new());
    }
    let start = len.saturating_sub(max_bytes as u64);
    let want = usize::try_from(len.saturating_sub(start)).ok()?;
    let mut buf = vec![0u8; want];
    let mut done = 0usize;
    while done < want {
        match rustix::io::pread(&stderr, &mut buf[done..], start + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return None,
        }
    }
    buf.truncate(done);
    Some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_single_linked_regular_file_of_this_uid_is_its_own() {
        let me = 1000;
        assert!(is_own(false, true, me, 1, me));
        assert!(!is_own(true, true, me, 1, me), "a symlink");
        assert!(!is_own(false, false, me, 1, me), "not a regular file");
        assert!(!is_own(false, true, me + 1, 1, me), "another uid's");
        assert!(!is_own(false, true, me, 2, me), "a second link");
        assert!(is_private(false, true, me, 1, 0o100600, me));
        assert!(!is_private(false, true, me, 1, 0o100640, me));
    }

    #[test]
    fn a_symlinked_sidecar_or_lockfile_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("x.db");
        create_file(&db).unwrap();
        assert!(own_db_files(&db).unwrap());
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), db_file(&db, "-wal")).unwrap();
        let err = own_db_files(&db).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        let lock = dir.path().join("x.lock");
        std::os::unix::fs::symlink(dir.path().join("target"), &lock).unwrap();
        assert!(lock_file(&lock).is_err());
        assert!(!dir.path().join("target").exists(), "followed the symlink");
    }

    #[test]
    fn a_hard_linked_database_is_refused_and_a_wide_one_tightened() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("x.db");
        create_file(&db).unwrap();
        fs::set_permissions(&db, Permissions::from_mode(0o644)).unwrap();
        assert!(own_db_files(&db).unwrap());
        assert_eq!(
            fs::metadata(&db).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::hard_link(&db, dir.path().join("other")).unwrap();
        assert!(own_db_files(&db).is_err());
        assert!(create_file(&db).is_err(), "replaced a file already there");
    }
}
