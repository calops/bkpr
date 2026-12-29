//! Pane process ownership on hosts without the Linux process tree.
use anyhow::{Context, Result, bail};
use bkpr_unix::{ProcessGroup, Signal};
use std::{
    thread,
    time::{Duration, Instant},
};

/// A pane's session leader, whose process group is retired before it is reaped.
pub(crate) struct OwnedChild {
    /// Present until drop.
    group: Option<ProcessGroup>,
    hung_up: bool,
    pub(crate) pid: Option<u32>,
}

impl OwnedChild {
    /// Own a freshly spawned PTY child. `portable-pty` makes it a session leader.
    pub(crate) fn new(child: Box<dyn portable_pty::Child + Send + Sync>) -> Result<Self> {
        let child: Box<dyn portable_pty::Child> = child;
        match child.downcast::<std::process::Child>() {
            Ok(child) => Ok(Self {
                pid: Some(child.id()),
                group: Some(ProcessGroup::adopt(*child)),
                hung_up: false,
            }),
            Err(mut child) => {
                let _ = child.kill();
                bail!("PTY child has no native wait ownership")
            }
        }
    }

    /// Return the leader's exit status. The first call to observe the exit hangs
    /// up and kills the rest of the group before reaping the leader.
    pub(crate) fn try_wait(&mut self) -> Result<Option<portable_pty::ExitStatus>> {
        if !self
            .group()
            .exited()
            .context("observe owned child exit without reaping")?
        {
            return Ok(None);
        }
        self.hang_up();
        let _ = self.group().signal(Signal::KILL);
        Ok(Some(self.group().wait()?.into()))
    }

    fn group(&mut self) -> &mut ProcessGroup {
        self.group.as_mut().expect("only drop takes the group")
    }

    fn hang_up(&mut self) {
        if !std::mem::replace(&mut self.hung_up, true) {
            let _ = self.group().signal(Signal::HUP);
        }
    }

    /// Hang up the group, then kill it if the leader outlives a short grace period.
    pub(crate) fn terminate(&mut self) -> Result<()> {
        self.hang_up();
        let grace = Instant::now() + Duration::from_millis(250);
        while Instant::now() < grace {
            if self.try_wait()?.is_some() {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(4));
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let _ = self.group().signal(Signal::KILL);
            if self.try_wait()?.is_some() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!(
                    "owned process cleanup deadline exceeded; termination is incomplete (root_exited=false)"
                );
            }
            thread::sleep(Duration::from_millis(4));
        }
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        if self.terminate().is_err()
            && let Some(group) = self.group.take()
        {
            // A leader stuck in the kernel must not block the pane thread.
            group.abandon();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Read,
        os::{
            fd::OwnedFd,
            unix::{net::UnixStream, process::CommandExt},
        },
        process::{Command, Stdio},
    };

    /// The returned stream reaches EOF once every process of the script is gone.
    fn pane(script: &str) -> (OwnedChild, UnixStream) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let child = Command::new("/bin/sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(OwnedFd::from(theirs))
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let child = OwnedChild::new(Box::new(child)).unwrap();
        assert_eq!(child.pid, Some(pid));
        (child, ours)
    }

    #[test]
    fn exit_status_is_published_only_after_the_group_is_retired() {
        let (mut child, mut stream) = pane("sleep 60 & exit 23");
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "leader did not exit");
            thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(status.exit_code(), 23);
        assert_eq!(
            stream
                .read(&mut [0; 1])
                .expect("helper outlived its leader"),
            0
        );
        child.terminate().unwrap();
        assert_eq!(child.try_wait().unwrap().unwrap().exit_code(), 23);
    }

    #[test]
    fn termination_hangs_up_once_then_kills_the_group() {
        // Only the helper reports hangups; both it and the leader survive them.
        let (mut child, mut stream) = pane(concat!(
            "sh -c 'trap \"echo hup\" HUP; echo ready; while :; do sleep 60 & wait; done' & ",
            "trap '' HUP; echo ready; wait; wait"
        ));
        let mut ready = [0; 12];
        stream.read_exact(&mut ready).unwrap();
        child.terminate().unwrap();
        child.terminate().unwrap();
        let mut output = String::new();
        stream.read_to_string(&mut output).unwrap();
        assert_eq!(output, "hup\n");
        assert!(!child.try_wait().unwrap().unwrap().success());
    }
}
