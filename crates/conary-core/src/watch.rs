//! Event-driven watch for a file inside an optional child directory.

use std::io;
use std::path::Path;

#[cfg(target_os = "linux")]
mod imp {
    use rustix::event::{EventfdFlags, PollFd, PollFlags, poll};
    use rustix::fd::{AsFd, OwnedFd};
    use rustix::ffi::CStr;
    use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
    use rustix::io::Errno;
    use std::io;
    use std::mem::MaybeUninit;
    use std::path::{Path, PathBuf};
    use std::thread::JoinHandle;

    pub(super) struct Watcher {
        stop: Option<OwnedFd>,
        thread: Option<JoinHandle<()>>,
    }

    impl Drop for Watcher {
        fn drop(&mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = rustix::io::write(&stop, &1u64.to_ne_bytes());
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    struct Target {
        parent_wd: i32,
        dir_wd: Option<i32>,
        child_path: PathBuf,
        target_paths: Vec<PathBuf>,
        child_name: Vec<u8>,
        target_names: Vec<Vec<u8>>,
    }

    impl Target {
        fn handle_event(&mut self, inot: impl AsFd, ev: &inotify::Event<'_>) -> bool {
            let wd = ev.wd();
            let flags = ev.events();
            let name = ev.file_name().map(CStr::to_bytes);
            if flags.contains(ReadFlags::QUEUE_OVERFLOW) {
                if self.dir_wd.is_none() {
                    self.dir_wd = arm_child(&inot, &self.child_path).ok().flatten();
                }
                return true;
            }
            if wd == self.parent_wd {
                if name == Some(self.child_name.as_slice()) {
                    if flags.intersects(ReadFlags::CREATE | ReadFlags::MOVED_TO) {
                        if self.dir_wd.is_none()
                            && let Ok(Some(new_wd)) = arm_child(&inot, &self.child_path)
                        {
                            self.dir_wd = Some(new_wd);
                            return self.target_paths.iter().any(|p| p.exists());
                        }
                    } else if flags.intersects(ReadFlags::DELETE | ReadFlags::MOVED_FROM) {
                        if let Some(old_wd) = self.dir_wd.take() {
                            let _ = inotify::remove_watch(&inot, old_wd);
                        }
                        return true;
                    }
                }
                return false;
            }
            if self.dir_wd == Some(wd) {
                if flags
                    .intersects(ReadFlags::DELETE_SELF | ReadFlags::MOVE_SELF | ReadFlags::IGNORED)
                {
                    if !flags.contains(ReadFlags::IGNORED) {
                        let _ = inotify::remove_watch(&inot, wd);
                    }
                    self.dir_wd = arm_child(&inot, &self.child_path).ok().flatten();
                    return true;
                }
                if name.is_some_and(|n| self.target_names.iter().any(|t| t == n)) {
                    return true;
                }
            }
            false
        }
    }

    fn arm_parent(inot: impl AsFd, parent: &Path) -> io::Result<i32> {
        inotify::add_watch(
            inot,
            parent,
            WatchFlags::CREATE | WatchFlags::MOVED_TO | WatchFlags::DELETE | WatchFlags::MOVED_FROM,
        )
        .map_err(io::Error::from)
    }

    fn arm_child(inot: impl AsFd, child: &Path) -> io::Result<Option<i32>> {
        match inotify::add_watch(
            inot,
            child,
            WatchFlags::MOVED_TO
                | WatchFlags::CLOSE_WRITE
                | WatchFlags::DELETE
                | WatchFlags::MOVED_FROM
                | WatchFlags::DELETE_SELF
                | WatchFlags::MOVE_SELF,
        ) {
            Ok(wd) => Ok(Some(wd)),
            Err(Errno::NOENT | Errno::NOTDIR) => Ok(None),
            Err(e) => Err(io::Error::from(e)),
        }
    }

    fn watch_loop(
        inot: OwnedFd,
        stop_rx: OwnedFd,
        mut target: Target,
        on_change: impl Fn() + Send + 'static,
    ) {
        let mut buf = [MaybeUninit::<u8>::uninit(); 4096];
        loop {
            let mut fds = [
                PollFd::new(&stop_rx, PollFlags::IN),
                PollFd::new(&inot, PollFlags::IN),
            ];
            match poll(&mut fds, None) {
                Ok(_) => {}
                Err(Errno::INTR) => continue,
                Err(_) => break,
            }
            if !fds[0].revents().is_empty() {
                break;
            }
            if fds[1].revents().is_empty() {
                continue;
            }
            let mut notify = false;
            let mut read_error = false;
            let mut reader = inotify::Reader::new(&inot, &mut buf);
            loop {
                let ev = match reader.next() {
                    Err(Errno::WOULDBLOCK) => break,
                    Err(Errno::INTR) => continue,
                    Err(_) => {
                        read_error = true;
                        break;
                    }
                    Ok(ev) => ev,
                };
                if target.handle_event(&inot, &ev) {
                    notify = true;
                }
            }
            if notify {
                on_change();
            }
            if read_error {
                break;
            }
        }
    }

    pub(super) fn spawn(
        parent: &Path,
        child_dir: &str,
        file_names: &[&str],
        on_change: impl Fn() + Send + 'static,
    ) -> io::Result<Watcher> {
        let inot =
            inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).map_err(io::Error::from)?;
        let stop_rx = rustix::event::eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)
            .map_err(io::Error::from)?;
        let stop_tx = stop_rx.try_clone()?;

        let parent_wd = arm_parent(&inot, parent)?;
        let child_path = parent.join(child_dir);
        let target_paths = file_names.iter().map(|n| child_path.join(n)).collect();
        let dir_wd = arm_child(&inot, &child_path)?;

        let target = Target {
            parent_wd,
            dir_wd,
            child_path,
            target_paths,
            child_name: child_dir.as_bytes().to_vec(),
            target_names: file_names.iter().map(|n| n.as_bytes().to_vec()).collect(),
        };

        let thread = std::thread::Builder::new()
            .name("conary-file-watch".into())
            .spawn(move || watch_loop(inot, stop_rx, target, on_change))?;

        Ok(Watcher {
            stop: Some(stop_tx),
            thread: Some(thread),
        })
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use std::io;
    use std::path::Path;

    pub(super) struct Watcher;

    pub(super) fn spawn(
        _parent: &Path,
        _child_dir: &str,
        _file_names: &[&str],
        _on_change: impl Fn() + Send + 'static,
    ) -> io::Result<Watcher> {
        Ok(Watcher)
    }
}

/// Watches `parent/child_dir/file_name` for creation, modification, atomic
/// replacement, or removal without creating `child_dir` if it does not yet exist.
pub struct FileWatch {
    _inner: imp::Watcher,
}

impl FileWatch {
    /// Starts watching `parent/child_dir/file_name`, invoking `on_change`
    /// whenever the target file appears, changes, or is removed.
    pub fn watch_nested(
        parent: &Path,
        child_dir: &str,
        file_name: &str,
        on_change: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        Self::watch_nested_any(parent, child_dir, &[file_name], on_change)
    }

    /// [`Self::watch_nested`], for any of `file_names` in `child_dir`.
    pub fn watch_nested_any(
        parent: &Path,
        child_dir: &str,
        file_names: &[&str],
        on_change: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let _inner = imp::spawn(parent, child_dir, file_names, on_change)?;
        Ok(Self { _inner })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::FileWatch;
    use std::fs;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn watches_nested_file_creation_replacement_and_removal_ignoring_others() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path();
        let (tx, rx) = mpsc::channel();
        let watch = FileWatch::watch_nested(parent, "flow", "machine.pause", move || {
            let _ = tx.send(());
        })
        .unwrap();

        // Creating the child directory must not create it prematurely or fire on unrelated files.
        let flow = parent.join("flow");
        assert!(!flow.exists());
        fs::write(parent.join("other.txt"), b"x").unwrap();
        fs::create_dir(&flow).unwrap();
        fs::write(flow.join(".tmp123456"), b"x").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());

        // Atomic rename into target wakes the watcher.
        let tmp = flow.join(".tmpABCDEF");
        let target = flow.join("machine.pause");
        fs::write(&tmp, b"{\"scope\":\"machine\"}").unwrap();
        fs::rename(&tmp, &target).unwrap();
        rx.recv_timeout(Duration::from_secs(2))
            .expect("atomic rename did not notify");
        while rx.try_recv().is_ok() {}

        // Direct write / overwrite wakes the watcher.
        fs::write(&target, b"{\"scope\":\"machine\",\"reason\":\"again\"}").unwrap();
        rx.recv_timeout(Duration::from_secs(2))
            .expect("direct write did not notify");
        while rx.try_recv().is_ok() {}

        // Removal wakes the watcher.
        fs::remove_file(&target).unwrap();
        rx.recv_timeout(Duration::from_secs(2))
            .expect("removal did not notify");

        // Unrelated files in the child directory remain ignored.
        fs::write(flow.join("ignored.json"), b"{}").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());

        drop(watch);
    }

    #[test]
    fn watches_each_of_several_names_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path();
        let flow = parent.join("flow");
        fs::create_dir(&flow).unwrap();
        let (tx, rx) = mpsc::channel();
        let watch = FileWatch::watch_nested_any(
            parent,
            "flow",
            &["machine.pause", "mailbox.nudge"],
            move || {
                let _ = tx.send(());
            },
        )
        .unwrap();
        fs::write(flow.join("other"), b"x").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        for name in ["mailbox.nudge", "machine.pause"] {
            fs::write(flow.join(name), b"x").unwrap();
            rx.recv_timeout(Duration::from_secs(2))
                .unwrap_or_else(|_| panic!("{name} did not notify"));
            while rx.try_recv().is_ok() {}
        }
        drop(watch);
    }
}
