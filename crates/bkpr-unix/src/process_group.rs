use rustix::{
    io::Errno,
    process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid},
};
use std::{
    io,
    os::unix::process::CommandExt,
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus},
};

/// A child process that leads its own process group.
///
/// The group is only ever signalled while its leader is unreaped, which keeps the
/// kernel from giving the group's number to an unrelated process. Dropping an
/// unreaped group kills it and waits for the leader.
#[derive(Debug)]
pub struct ProcessGroup {
    child: Child,
    /// Set before the reap: from then on the group's number may belong to others.
    reaped: bool,
    /// Only set while a consumed value is being dropped.
    abandoned: bool,
}

impl ProcessGroup {
    /// Start `command` as the leader of a new process group.
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        command.process_group(0).spawn().map(Self::adopt)
    }

    /// Take ownership of an unreaped child that already leads its own group,
    /// for example because it called `setsid`.
    pub fn adopt(child: Child) -> Self {
        Self {
            child,
            reaped: false,
            abandoned: false,
        }
    }

    /// Give up ownership without signalling, reaping or blocking. An unreaped
    /// leader stays the caller's child and becomes a zombie when it exits.
    pub fn abandon(mut self) {
        self.abandoned = true;
    }

    /// The leader's process ID, which is also the group's ID.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Take the leader's piped standard input, if any.
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    /// Take the leader's piped standard output, if any.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    /// Take the leader's piped standard error, if any.
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    /// Report whether the leader has exited, without reaping it.
    pub fn exited(&self) -> io::Result<bool> {
        if self.reaped {
            return Ok(true);
        }
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        let status = rustix::io::retry_on_intr(|| waitid(WaitId::Pid(self.leader()), options))?;
        Ok(status.is_some())
    }

    /// Signal every member of the group. Does nothing once the leader is reaped
    /// or when no member is left to signal.
    pub fn signal(&self, signal: Signal) -> io::Result<()> {
        if self.reaped {
            return Ok(());
        }
        match kill_process_group(self.leader(), signal) {
            Ok(()) | Err(Errno::SRCH) => Ok(()),
            // macOS reports this for a group whose only member is a zombie. Linux can signal
            // one, so there it always means a member that this user must not signal.
            #[cfg(target_os = "macos")]
            Err(Errno::PERM) if self.exited()? => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Wait for the leader to exit and reap it, leaving other members running.
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.reaped = true;
        self.child.wait()
    }

    /// Kill the whole group, then reap the leader and return its native status.
    /// The leader is reaped even when signalling the group fails.
    pub fn terminate(&mut self) -> io::Result<ExitStatus> {
        let signalled = self.signal(Signal::KILL);
        if !self.reaped {
            let _ = self.child.kill();
        }
        let status = self.wait()?;
        signalled?;
        Ok(status)
    }

    fn leader(&self) -> Pid {
        Pid::from_child(&self.child)
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if !self.reaped && !self.abandoned {
            let _ = self.terminate();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        os::{fd::OwnedFd, unix::net::UnixStream, unix::process::ExitStatusExt},
        process::Stdio,
        time::{Duration, Instant},
    };

    /// The returned stream is the script's standard input and output. It reaches
    /// EOF once every process of the script is gone.
    fn shell(script: &str) -> (ProcessGroup, UnixStream) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", script])
            .stdin(OwnedFd::from(theirs.try_clone().unwrap()))
            .stdout(OwnedFd::from(theirs))
            .stderr(Stdio::null());
        (ProcessGroup::spawn(&mut command).unwrap(), ours)
    }

    fn await_exit(group: &ProcessGroup) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !group.exited().unwrap() {
            assert!(Instant::now() < deadline, "leader did not exit");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn assert_group_gone(stream: &mut UnixStream) {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(stream.read(&mut [0; 1]).unwrap(), 0);
    }

    #[test]
    fn terminate_kills_helpers_of_an_exited_leader_and_keeps_its_status() {
        let (mut group, mut stream) = shell("sleep 60 & exit 7");
        await_exit(&group);
        await_exit(&group); // Observation must not consume the exit.
        assert_eq!(group.terminate().unwrap().code(), Some(7));
        assert_group_gone(&mut stream);
        assert_eq!(group.terminate().unwrap().code(), Some(7));
    }

    #[test]
    fn terminate_kills_a_running_group() {
        let (mut group, mut stream) = shell("sleep 60 & wait");
        assert!(!group.exited().unwrap());
        assert_eq!(
            group.terminate().unwrap().signal(),
            Some(Signal::KILL.as_raw())
        );
        assert_group_gone(&mut stream);
    }

    /// Leaves a helper that echoes one line once the test sends it.
    const ECHO_HELPER: &str = "exec 3<&0; (read line <&3; echo $line) &";

    fn assert_helper_alive(stream: &mut UnixStream) {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(b"ping\n").unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        assert_eq!(reply, "ping\n");
    }

    #[test]
    fn nothing_is_signalled_after_the_leader_is_reaped() {
        // The helper stands in for a process that reused the released number.
        let (mut group, mut stream) = shell(ECHO_HELPER);
        assert!(group.wait().unwrap().success());
        group.signal(Signal::KILL).unwrap();
        group.terminate().unwrap();
        drop(group);
        assert_helper_alive(&mut stream);
    }

    #[test]
    fn abandon_neither_signals_nor_reaps() {
        let (group, mut stream) = shell(ECHO_HELPER);
        await_exit(&group);
        let leader = group.leader();
        group.abandon();
        assert_helper_alive(&mut stream);
        assert!(
            waitid(WaitId::Pid(leader), WaitIdOptions::EXITED)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn drop_retires_an_unreaped_group() {
        let (group, mut stream) = shell("sleep 60 & wait");
        drop(group);
        assert_group_gone(&mut stream);
    }
}
