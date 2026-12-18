//! `cn ledger access`: every top-level entry of the ledger's directory belongs
//! to the ledger's user, with any stray POSIX ACLs stripped (`unacl`) and any
//! private or unexpected directory narrowed to `0700` (its regular files closed
//! to no access outside the owner). A shared directory ([`WRITABLE_DIRS`]:
//! `train`, `segments`, `checkpoints`) stays shared while its own mode lets
//! others read, and any unexpected subdirectory inside it is closed to `0700`.
//!
//! It runs as root, in a directory other local users may read or traverse, so
//! it never goes by a name twice: each entry is opened once without following a
//! link (`O_PATH | O_NOFOLLOW`), its owner set through that descriptor, and
//! its mode/ACLs read and updated through `/proc/self/fd`, which leads to that
//! inode and no other. A link is made the ledger user's and nothing more: what
//! it leads to is never touched.

use std::ffi::{CStr, CString};
use std::fs::{DirBuilder, File};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use conary_core::layout::{self, EntryKind};
use rustix::fs::{self, AtFlags, FileType, FlockOperation, Mode, OFlags, Stat};
use rustix::io::Errno;
use rustix::process::Uid;

/// The files Conary's writer opens in place (`conary-core`'s `layout::WRITABLE_FILES`).
#[cfg(test)]
pub const WRITABLE: &[&str] = layout::WRITABLE_FILES;

/// The directories in the ledger that stay shared while readable (`conary-core`'s
/// `layout::WRITABLE_DIRS`: `train`, `segments`, `checkpoints`).
#[cfg(test)]
pub const WRITABLE_DIRS: &[&str] = layout::WRITABLE_DIRS;

const ACCESS: &str = "system.posix_acl_access";
const DEFAULT: &str = "system.posix_acl_default";
const LOCK_POLL: Duration = Duration::from_millis(20);
const LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const ROOT_LOCK_DIR: &str = "/run/conary-access";

/// Whose the ledger is.
#[derive(Clone, Copy, Debug)]
pub struct Access {
    /// The ledger owner's uid.
    pub owner: u32,
}

/// The uid `/etc/passwd`'s text `passwd` gives `name`.
pub fn uid_of(passwd: &str, name: &str) -> Option<u32> {
    passwd.lines().find_map(|line| {
        let mut f = line.split(':');
        if f.next() != Some(name) {
            return None;
        }
        f.nth(1)?.parse().ok()
    })
}

/// Acquires a bounded exclusive advisory `flock` on `file`, retrying on `EINTR`
/// and polling up to `timeout` before failing with [`io::ErrorKind::TimedOut`].
fn lock_exclusive(file: &File, timeout: Duration) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        match fs::flock(file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(()),
            Err(Errno::INTR) => continue,
            Err(Errno::WOULDBLOCK) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for exclusive file lock",
                    ));
                }
                thread::sleep(LOCK_POLL.min(deadline.saturating_duration_since(now)));
            }
            Err(e) => return Err(io::Error::from_raw_os_error(e.raw_os_error())),
        }
    }
}

/// One of the directory's entries (or the directory itself, with no name),
/// held open without following a link.
#[derive(Debug)]
struct Pinned {
    name: Option<CString>,
    fd: OwnedFd,
}

impl Pinned {
    /// Its inode, as `/proc` leads to it.
    fn proc(&self) -> String {
        format!("/proc/self/fd/{}", self.fd.as_raw_fd())
    }

    fn stat(&self) -> rustix::io::Result<Stat> {
        fs::fstat(&self.fd)
    }
}

/// Visit each entry of the directory open (to read) at `fd`, pinned one at a
/// time without following a link, so open descriptors stay bounded regardless
/// of directory size. An entry gone since it was listed is skipped.
fn for_each_pinned(
    fd: &OwnedFd,
    mut f: impl FnMut(Pinned) -> rustix::io::Result<()>,
) -> rustix::io::Result<()> {
    for entry in fs::Dir::read_from(fd)? {
        let name = entry?.file_name().to_owned();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        match fs::openat(fd, name.as_c_str(), flags, Mode::empty()) {
            Ok(entry) => f(Pinned {
                name: Some(name),
                fd: entry,
            })?,
            Err(Errno::NOENT) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Visit each entry of the directory `dir` pins, one at a time through
/// `dir`'s own descriptor, never by a name twice.
fn for_each_entry(
    dir: &Pinned,
    f: impl FnMut(Pinned) -> rustix::io::Result<()>,
) -> rustix::io::Result<()> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    for_each_pinned(&fs::openat(&dir.fd, c".", flags, Mode::empty())?, f)
}

/// Set the ledger's access in `dir`, saying what failed through `say`.
/// Returns whether anything failed: an entry that fails doesn't stop the rest.
/// Serialized with a bounded exclusive `flock` on a private lock file outside
/// `dir` (under `/run/conary-access` when run as root) so no local user can
/// block settlement and no files are added to `dir`.
pub fn set(dir: &Path, access: &Access, say: &mut dyn FnMut(String)) -> bool {
    set_with_lock(dir, access, &default_lock_dir(), LOCK_TIMEOUT, say)
}

fn set_with_lock(
    dir: &Path,
    access: &Access,
    lock_dir: &Path,
    timeout: Duration,
    say: &mut dyn FnMut(String),
) -> bool {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = match fs::open(dir, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return false,
        Err(e) => {
            say(format!("{}: {e}", dir.display()));
            return true;
        }
    };
    let dir_stat = match fs::fstat(&fd) {
        Ok(st) => st,
        Err(e) => {
            say(format!("{}: {e}", dir.display()));
            return true;
        }
    };
    let _lock = match acquire_lock(lock_dir, &dir_stat, timeout) {
        Ok(lock) => lock,
        Err(e) => {
            say(format!("{}: {e}", dir.display()));
            return true;
        }
    };
    let root = Pinned { name: None, fd };
    let mut failed = settle(access, &root, In::Ledger, ".", say);
    if let Err(e) = for_each_pinned(&root.fd, |entry| {
        let name = entry
            .name
            .as_deref()
            .map_or(".".into(), CStr::to_string_lossy);
        failed |= settle(access, &entry, In::Ledger, &name, say);
        Ok(())
    }) {
        say(format!("{}: {e}", dir.display()));
        failed = true;
    }
    failed
}

fn default_lock_dir() -> PathBuf {
    let euid = rustix::process::geteuid().as_raw();
    let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    lock_dir_for(euid, xdg.as_deref(), &std::env::temp_dir())
}

fn lock_dir_for(euid: u32, xdg_runtime_dir: Option<&Path>, temp_dir: &Path) -> PathBuf {
    if euid == 0 {
        return PathBuf::from(ROOT_LOCK_DIR);
    }
    if let Some(runtime) = xdg_runtime_dir
        && !runtime.as_os_str().is_empty()
        && std::fs::symlink_metadata(runtime).is_ok_and(|meta| {
            meta.is_dir() && meta.uid() == euid && meta.permissions().mode() & 0o077 == 0
        })
    {
        return runtime.join("conary-access");
    }
    temp_dir.join(format!("conary-access-{euid}"))
}

fn lock_file_name(dir_stat: &Stat) -> String {
    format!("{:x}-{:x}.lock", dir_stat.st_dev, dir_stat.st_ino)
}

/// Acquire a bounded exclusive `flock` on a caller-private `0600` lock file
/// inside a `0700` directory outside `dir`.
fn acquire_lock(lock_dir: &Path, dir_stat: &Stat, timeout: Duration) -> io::Result<File> {
    let euid = rustix::process::geteuid().as_raw();
    match DirBuilder::new().mode(0o700).create(lock_dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir_fd = fs::open(lock_dir, dir_flags, Mode::empty()).map_err(io::Error::from)?;
    let lock_dir_stat = fs::fstat(&dir_fd).map_err(io::Error::from)?;
    if lock_dir_stat.st_uid != euid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{}: lock directory owned by uid {}, expected {euid}",
                lock_dir.display(),
                lock_dir_stat.st_uid
            ),
        ));
    }
    if lock_dir_stat.st_mode & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{}: lock directory mode {:04o} is accessible to other users",
                lock_dir.display(),
                lock_dir_stat.st_mode & 0o7777
            ),
        ));
    }

    let name = lock_file_name(dir_stat);
    let lock_name = CString::new(name.as_str()).expect("hex dev-ino lock name has no NUL");
    let file_flags = OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let lock_fd = fs::openat(
        &dir_fd,
        lock_name.as_c_str(),
        file_flags,
        Mode::from_raw_mode(0o600),
    )
    .map_err(io::Error::from)?;
    let lock_stat = fs::fstat(&lock_fd).map_err(io::Error::from)?;
    if FileType::from_raw_mode(lock_stat.st_mode) != FileType::RegularFile
        || lock_stat.st_uid != euid
        || lock_stat.st_mode & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{}/{name}: lock file must be a private 0600 regular file owned by uid {euid}",
                lock_dir.display()
            ),
        ));
    }
    let file = File::from(lock_fd);
    lock_exclusive(&file, timeout)?;
    Ok(file)
}

/// Where an entry is: in the ledger's directory (or that directory itself),
/// or in a shared directory in it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum In {
    Ledger,
    Shared,
}

/// [`one`] on `p`, called `name` in what it says: whether it, or anything
/// in it, failed. An entry that fails doesn't stop the rest.
fn settle(access: &Access, p: &Pinned, at: In, name: &str, say: &mut dyn FnMut(String)) -> bool {
    match one(access, p, at, name, say) {
        Ok(failed) => failed,
        Err(e) => {
            say(format!("{name}: {e}"));
            true
        }
    }
}

/// Whether a directory with `mode` is its owner's alone: no permission bit
/// for its group or anyone else, which with an ACL are its mask, and so
/// every named entry's reach.
fn private(mode: u32) -> bool {
    mode & 0o077 == 0
}

fn one(
    access: &Access,
    p: &Pinned,
    at: In,
    name: &str,
    say: &mut dyn FnMut(String),
) -> rustix::io::Result<bool> {
    if p.stat()?.st_uid != access.owner {
        // The descriptor's own inode: a link stays a link, owned by the ledger user.
        let owner = Some(Uid::from_raw(access.owner));
        fs::chownat(&p.fd, c"", owner, None, AtFlags::EMPTY_PATH)?;
    }
    // Read again: a chown clears set-id bits.
    let st = p.stat()?;
    let kind = FileType::from_raw_mode(st.st_mode);
    if !matches!(kind, FileType::RegularFile | FileType::Directory) {
        return Ok(false);
    }
    let dir = kind == FileType::Directory;
    let path = p.proc();
    let now = read(&path, ACCESS)?;
    let default_now = if dir { read(&path, DEFAULT)? } else { None };
    let what = match (at, p.name.as_deref(), dir) {
        (In::Shared, _, true) => What::Dir,
        (In::Shared, _, false) => What::SharedFile,
        (In::Ledger, None, _) => What::Ledger,
        (In::Ledger, Some(n), true) => match n.to_str().ok().and_then(layout::classify) {
            Some(EntryKind::WritableDir) => {
                // Its own mode, read after the chown on the inode pinned, so
                // nothing renamed in or out since changes what decides it.
                if !private(st.st_mode) {
                    What::SharedDir
                } else {
                    What::Dir
                }
            }
            Some(
                EntryKind::PrivateDir
                | EntryKind::SecretKey
                | EntryKind::WritableFile
                | EntryKind::ReplacedFile,
            )
            | None => What::Dir,
        },
        (In::Ledger, Some(_), false) => What::File,
    };
    let limit = match what {
        What::Dir => 0o700,
        _ => 0o777,
    };
    if now.is_some() || limit != 0o777 {
        unacl(p, now.as_ref(), limit)?;
    }
    if default_now.is_some() {
        remove_xattr(&path, DEFAULT)?;
    }
    match what {
        // An unshared directory (`cache`, `index`, or unexpected): strip ACLs
        // on its regular files and keep them no wider than its mode allows.
        What::Dir => strip_entries(p, reach(p.stat()?.st_mode))?,
        // Shared directory entries are checked the same way as the ledger's.
        What::SharedDir => {
            let mut failed = false;
            for_each_entry(p, |e| {
                let each = format!(
                    "{name}/{}",
                    e.name.as_deref().map_or("".into(), CStr::to_string_lossy)
                );
                failed |= settle(access, &e, In::Shared, &each, say);
                Ok(())
            })?;
            return Ok(failed);
        }
        What::Ledger | What::File | What::SharedFile => {}
    }
    Ok(false)
}

/// Take the access ACL `read` (if any) off the inode `p` pins, and leave
/// its mode no wider than [`stripped`] and the permission bits `limit`.
fn unacl(p: &Pinned, read: Option<&Acl>, limit: u32) -> rustix::io::Result<()> {
    let path = p.proc();
    if read.is_some() {
        remove_xattr(&path, ACCESS)?;
    }
    let mode = p.stat()?.st_mode;
    let narrowed = read.map_or(mode & 0o7777, |acl| stripped(mode, acl)) & (0o7000 | limit);
    if narrowed != mode & 0o7777 {
        fs::chmod(&path, Mode::from_raw_mode(narrowed))?;
    }
    Ok(())
}

/// Remove xattr `name` from `path`, tolerating `ENODATA` and `ENOENT` in case
/// the attribute or entry was already cleared since it was read.
fn remove_xattr(path: &str, name: &str) -> rustix::io::Result<()> {
    ignore_missing_xattr(fs::removexattr(path, name))
}

fn ignore_missing_xattr(res: rustix::io::Result<()>) -> rustix::io::Result<()> {
    match res {
        Ok(()) | Err(Errno::NODATA | Errno::NOENT) => Ok(()),
        Err(e) => Err(e),
    }
}

/// The permission bits a file in a directory with `mode` may have: none
/// for a class that can't search the directory, and so never reaches it.
fn reach(mode: u32) -> u32 {
    [6, 3, 0]
        .into_iter()
        .filter(|shift| (mode >> shift) & 1 == 1)
        .map(|shift| 7 << shift)
        .sum()
}

/// The mode an inode keeps once its ACL `acl` is gone, `mode` being its
/// mode with the ACL off (whose group bits are what the mask was): each
/// class with what it had in effect, and no more.
fn stripped(mode: u32, acl: &Acl) -> u32 {
    let group = acl.perm(GROUP_OBJ).map_or(7, u32::from);
    mode & (0o7707 | group << 3)
}

/// No ACL on any regular file in the directory `dir`, each pinned as the
/// ledger's entries are, and no permission bit outside `limit`.
fn strip_entries(dir: &Pinned, limit: u32) -> rustix::io::Result<()> {
    for_each_entry(dir, |file| {
        if FileType::from_raw_mode(file.stat()?.st_mode) != FileType::RegularFile {
            return Ok(());
        }
        unacl(&file, read(&file.proc(), ACCESS)?.as_ref(), limit)
    })
}

/// Which of the ledger's entries an inode is.
#[derive(Clone, Copy, Debug)]
enum What {
    /// The ledger's directory itself.
    Ledger,
    /// A shared directory (`train`, `segments`, `checkpoints`).
    SharedDir,
    /// Any private or unexpected directory (`cache`, `index`, or subdirs).
    Dir,
    /// Any file at the top level of the ledger directory.
    File,
    /// A regular file inside a shared directory.
    SharedFile,
}

/// The ACL `name` of the inode at `path`, if it has one.
fn read(path: &str, name: &str) -> rustix::io::Result<Option<Acl>> {
    let mut buf = vec![0u8; 65536];
    match fs::getxattr(path, name, &mut buf[..]) {
        Ok(n) => Acl::decode(&buf[..n]).map(Some).ok_or(Errno::INVAL),
        // A file system without ACLs has none to take away.
        Err(Errno::NODATA | Errno::NOTSUP) => Ok(None),
        Err(e) => Err(e),
    }
}

const GROUP_OBJ: u16 = 0x04;

/// One entry, as the kernel keeps it: sorted by tag, then id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Entry {
    tag: u16,
    id: u32,
    perm: u16,
}

/// An ACL in the kernel's form (its xattr, version 2).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Acl(Vec<Entry>);

impl Acl {
    fn decode(bytes: &[u8]) -> Option<Self> {
        let (version, rest) = bytes.split_first_chunk::<4>()?;
        if u32::from_le_bytes(*version) != 2 || rest.len() % 8 != 0 {
            return None;
        }
        let (chunks, _) = rest.as_chunks::<8>();
        let mut entries: Vec<Entry> = chunks
            .iter()
            .map(|e| Entry {
                tag: u16::from_le_bytes([e[0], e[1]]),
                perm: u16::from_le_bytes([e[2], e[3]]),
                id: u32::from_le_bytes([e[4], e[5], e[6], e[7]]),
            })
            .collect();
        entries.sort();
        Some(Acl(entries))
    }

    fn perm(&self, tag: u16) -> Option<u16> {
        self.0.iter().find(|e| e.tag == tag).map(|e| e.perm)
    }
}

#[cfg(test)]
mod tests;
