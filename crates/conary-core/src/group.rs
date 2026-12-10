//! A child started as the leader of a process group of its own, so that a
//! deadline ends whatever it started too. Killing only the child leaves a
//! descendant it was waiting on running, free to finish what the caller
//! already took for not done.
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus};

/// Starts `command` in a new process group it leads.
pub fn spawn(command: &mut Command) -> std::io::Result<Child> {
    command.process_group(0).spawn()
}

/// Kills every process of the group `child` leads, and reaps `child`.
pub fn kill(child: &mut Child) {
    let group = rustix::process::Pid::from_child(child);
    let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    let _ = child.kill();
    let _ = child.wait();
}

/// A child leading a process group of its own, for a caller that wants its
/// status. Its exit is seen without reaping it, and only [`Leader::end`]
/// reaps it, after killing the group: until then the exited leader still
/// holds its PID, so the group's ID can't have been handed to an unrelated
/// process the kill would hit. Dropped unended, it is killed and reaped.
pub struct Leader(Option<Child>);

impl Leader {
    /// Starts `command` in a new process group it leads.
    pub fn spawn(command: &mut Command) -> std::io::Result<Self> {
        spawn(command).map(|child| Self(Some(child)))
    }

    /// Whether the leader has ended, by exit or signal, leaving it unreaped.
    pub fn exited(&self) -> std::io::Result<bool> {
        let child = self
            .0
            .as_ref()
            .expect("a leader is only taken by end or drop");
        use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        Ok(waitid(WaitId::Pid(Pid::from_child(child)), options)?.is_some())
    }

    /// Kills whatever is left of the group, then reaps the leader for its
    /// status.
    pub fn end(mut self) -> std::io::Result<ExitStatus> {
        let mut child = self
            .0
            .take()
            .expect("a leader is only taken by end or drop");
        let group = rustix::process::Pid::from_child(&child);
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        child.wait()
    }
}

impl Drop for Leader {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            kill(&mut child);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// A wrapper waiting on a command it started: killed as a group, the
    /// command never gets to write its marker.
    #[test]
    fn a_killed_group_takes_its_descendants_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let mut child = spawn(
            Command::new("/bin/sh")
                .arg("-c")
                .arg(r#"sh -c 'sleep 1; touch "$0"' "$0"; true"#)
                .arg(&marker),
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        kill(&mut child);
        let until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < until {
            assert!(!marker.exists(), "a descendant outlived its group's kill");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn ended(leader: &Leader) {
        let until = Instant::now() + Duration::from_secs(5);
        while !leader.exited().unwrap() {
            assert!(Instant::now() < until, "the leader never ended");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Seen to have exited, the leader is still unreaped, a zombie holding
    /// its PID and so its group's ID, until `end` kills the group and reaps
    /// it for the status it exited with.
    #[test]
    fn an_exited_leader_stays_unreaped_until_its_group_is_killed() {
        use std::os::unix::process::ExitStatusExt as _;
        let leader = Leader::spawn(Command::new("/bin/sh").arg("-c").arg("exit 3")).unwrap();
        let pid = leader.0.as_ref().unwrap().id();
        ended(&leader);
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let state = stat.rsplit_once(") ").unwrap().1.split(' ').next().unwrap();
        assert_eq!(
            state, "Z",
            "the exited leader was reaped before its group was killed"
        );
        assert_eq!(leader.end().unwrap().code(), Some(3));

        let running = Leader::spawn(Command::new("/bin/sh").arg("-c").arg("sleep 5")).unwrap();
        assert!(!running.exited().unwrap());
        assert_eq!(running.end().unwrap().signal(), Some(9));

        let killed = Leader::spawn(Command::new("/bin/sh").arg("-c").arg("kill -9 $$")).unwrap();
        ended(&killed);
        assert_eq!(killed.end().unwrap().signal(), Some(9));
    }
}
