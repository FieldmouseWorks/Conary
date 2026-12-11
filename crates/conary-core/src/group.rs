//! A child started as the leader of a process group of its own, so that a
//! deadline ends whatever it started too. Killing only the child leaves a
//! descendant it was waiting on running, free to finish what the caller
//! already took for not done.
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};

/// Starts `command` in a new process group it leads.
pub fn spawn(command: &mut Command) -> std::io::Result<Child> {
    command.process_group(0).spawn()
}

/// Whether `child` has exited, leaving it unreaped. Its zombie keeps its
/// process ID, and so its group's, from being given to another process, so
/// `kill` after this still reaches only what `child` started. Reaping it first
/// (`Child::try_wait`) frees that ID for reuse.
pub fn exited(child: &Child) -> std::io::Result<bool> {
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    Ok(waitid(WaitId::Pid(Pid::from_child(child)), options)?.is_some())
}

/// Kills every process of the group `child` leads, and reaps `child`. Call it
/// only while `child` is unreaped (see `exited`): once reaped, its group ID
/// can belong to another group.
pub fn kill(child: &mut Child) {
    let group = rustix::process::Pid::from_child(child);
    let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    let _ = child.kill();
    let _ = child.wait();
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

    /// A leader seen to exit stays unreaped, so its group's ID is still its
    /// own when the group is killed; its own exit status survives the kill.
    #[test]
    fn an_exited_leader_holds_its_group_until_killed() {
        let mut child = spawn(Command::new("/bin/sh").arg("-c").arg("exit 7")).unwrap();
        let group = rustix::process::Pid::from_child(&child);
        let until = Instant::now() + Duration::from_secs(10);
        while !exited(&child).unwrap() {
            assert!(Instant::now() < until, "the leader never exited");
            std::thread::sleep(Duration::from_millis(5));
        }
        rustix::process::test_kill_process_group(group)
            .expect("the group's ID was released before its kill");
        kill(&mut child);
        assert_eq!(child.wait().unwrap().code(), Some(7));
        assert!(rustix::process::test_kill_process_group(group).is_err());
    }
}
