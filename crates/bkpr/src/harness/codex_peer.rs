//! Narrow provenance port of core transport.rs/harness_process.rs; keep kernel birth checks aligned.
use bkpr_unix::{ExitWitness, PeerCredentials, PollFd, PollFlags, poll_until};
use std::os::unix::net::UnixStream;

use anyhow::{Context, Result, ensure};

#[derive(Clone, Debug, Eq, PartialEq)]
struct Process {
    pid: i32,
    parent: i32,
    birth: [u64; 2],
    tty: u64,
}

pub(super) struct Root(Process);
impl Root {
    pub fn current() -> Result<Self> {
        Ok(Self(process(std::process::id() as i32)?))
    }
}

pub(super) struct Peer {
    process: Process,
    #[cfg(target_os = "linux")]
    exit: ExitWitness,
    #[cfg(target_os = "macos")]
    version: u32,
}
impl Peer {
    pub fn authenticate(stream: &UnixStream) -> Result<Self> {
        let credentials =
            PeerCredentials::of(stream).context("Codex relay socket peer credentials")?;
        #[cfg(target_os = "linux")]
        let exit = ExitWitness::of_peer(stream)
            .context("Codex relay birth authentication requires SO_PEERPIDFD")?;
        let peer = Self {
            process: process(credentials.pid)?,
            #[cfg(target_os = "linux")]
            exit,
            #[cfg(target_os = "macos")]
            version: credentials.version,
        };
        peer.pinned()?;
        Ok(peer)
    }

    pub fn validate(&self, root: &Root) -> Result<()> {
        self.pinned()?;
        let mut current = process(self.process.pid)?;
        ensure!(
            current == self.process,
            "Codex relay peer birth or ancestry changed"
        );
        let mut chain = Vec::new();
        for _ in 0..128 {
            let reached = current.pid == root.0.pid;
            let parent = current.parent;
            chain.push(current);
            if reached {
                ensure!(
                    chain.last() == Some(&root.0),
                    "Codex relay launch root birth or TTY changed"
                );
                for expected in &chain {
                    ensure!(
                        process(expected.pid)? == *expected,
                        "Codex relay ancestry is no longer live"
                    );
                }
                self.pinned()?;
                return Ok(());
            }
            ensure!(
                parent > 0 && !chain.iter().any(|item| item.pid == parent),
                "Codex relay peer is outside this owned launch"
            );
            current = process(parent)?;
        }
        anyhow::bail!("Codex relay peer is outside this owned launch")
    }

    /// Begin the handoff with an exit witness, then wait for the caller's lifetime
    /// or the watch-only control socket to end. These are independent: another
    /// process holding the control socket open cannot extend the caller's lifetime.
    pub fn hold_upload_lease(
        &self,
        relay: &UnixStream,
        handoff: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        #[cfg(target_os = "linux")]
        let exit = &self.exit;
        #[cfg(target_os = "macos")]
        let exit =
            &ExitWitness::observe(self.process.pid).context("observing Codex relay peer exit")?;
        // Darwin registers a PID; check the audit-token version after installing
        // the watch. The handoff separately checks full ancestry after the ACK.
        self.pinned()?;
        handoff()?;
        let mut descriptors = [
            PollFd::new(relay, PollFlags::IN),
            PollFd::new(exit, PollFlags::IN),
        ];
        // EOF, relay shutdown and unsolicited control traffic all end the lease.
        poll_until(&mut descriptors, None)?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn pinned(&self) -> Result<()> {
        ensure!(
            self.exit.is_alive(),
            "Codex relay original socket peer exited"
        );
        Ok(())
    }
    #[cfg(target_os = "macos")]
    fn pinned(&self) -> Result<()> {
        ensure!(
            bkpr_unix::pid_version(self.process.pid)? == self.version,
            "Codex relay original socket peer PID version changed"
        );
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn process(pid: i32) -> Result<Process> {
    use std::os::unix::fs::MetadataExt;
    ensure!(pid > 0, "invalid Codex relay process");
    let directory = std::path::PathBuf::from(format!("/proc/{pid}"));
    ensure!(
        std::fs::metadata(&directory)?.uid() == rustix::process::geteuid().as_raw(),
        "Codex relay process belongs to another user"
    );
    let stat = std::fs::read_to_string(directory.join("stat"))?;
    let mut fields = stat
        .rsplit_once(") ")
        .context("invalid Codex relay process identity")?
        .1
        .split_whitespace();
    let state = fields.next().context("missing Codex relay process state")?;
    ensure!(
        !matches!(state, "Z" | "X" | "x" | "T" | "t"),
        "Codex relay process is not live"
    );
    let parent = fields
        .next()
        .context("missing Codex relay process parent")?
        .parse()?;
    let tty = fields
        .nth(2)
        .context("missing Codex relay process TTY")?
        .parse::<i64>()? as u64;
    let birth = fields
        .nth(14)
        .context("missing Codex relay process birth")?
        .parse()?;
    Ok(Process {
        pid,
        parent,
        birth: [birth, 0],
        tty,
    })
}

#[cfg(target_os = "macos")]
fn process(pid: i32) -> Result<Process> {
    const PROC_FLAG_INEXIT: u32 = 4;
    ensure!(pid > 0, "invalid Codex relay process");
    let info = bkpr_unix::process_info(pid).context("Codex relay process identity")?;
    ensure!(
        info.pbi_uid == rustix::process::geteuid().as_raw()
            && !matches!(info.pbi_status, libc::SSTOP | libc::SZOMB)
            && info.pbi_flags & PROC_FLAG_INEXIT == 0,
        "Darwin Codex relay process is not a live same-user process"
    );
    Ok(Process {
        pid,
        parent: info.pbi_ppid as i32,
        birth: [info.pbi_start_tvsec, info.pbi_start_tvusec],
        tty: u64::from(info.e_tdev),
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use rustix::process::{Pid, Signal, WaitOptions, kill_process, waitpid};
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::UnixListener;
    use std::{sync::mpsc, thread, time::Duration};

    struct Child(i32);
    impl Drop for Child {
        fn drop(&mut self) {
            let pid = Pid::from_raw(self.0);
            let _ = kill_process(pid.unwrap(), Signal::KILL);
            let _ = waitpid(pid, WaitOptions::empty());
        }
    }
    #[expect(unsafe_code, reason = "a forked child may only make raw calls")]
    fn child_connect(path: &std::path::Path) -> Child {
        let mut address = libc::sockaddr_un {
            sun_family: libc::AF_UNIX as libc::sa_family_t,
            sun_path: [0; 108],
        };
        let bytes = path.as_os_str().as_bytes();
        assert!(bytes.len() < address.sun_path.len());
        for (target, source) in address.sun_path.iter_mut().zip(bytes) {
            *target = *source as libc::c_char;
        }
        // SAFETY: the child only makes the async-signal-safe calls below.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            // SAFETY: only async-signal-safe calls until `_exit`, on memory that outlives them.
            // The child never returns, so it drops nothing that the parent owns.
            unsafe {
                let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
                if fd < 0
                    || libc::connect(
                        fd,
                        (&address as *const libc::sockaddr_un).cast(),
                        std::mem::size_of_val(&address) as libc::socklen_t,
                    ) != 0
                {
                    libc::_exit(2);
                }
                let ready = b"x";
                libc::write(fd, ready.as_ptr().cast(), 1);
                let mut byte = 0_u8;
                libc::read(fd, (&mut byte as *mut u8).cast(), 1);
                libc::_exit(0);
            }
        }
        Child(pid)
    }

    #[test]
    fn original_socket_peer_requires_live_birth_and_owned_root_ancestry() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("peer.sock");
        let listener = UnixListener::bind(&path)?;
        let first = child_connect(&path);
        let (mut first_stream, _) = listener.accept()?;
        first_stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        first_stream.read_exact(&mut [0])?;
        let first_peer = Peer::authenticate(&first_stream)?;
        first_peer.validate(&Root::current()?)?;
        let launch_root = Root(process(first.0)?);
        first_peer.validate(&launch_root)?;
        let second = child_connect(&path);
        let (mut second_stream, _) = listener.accept()?;
        second_stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        second_stream.read_exact(&mut [0])?;
        let sibling_peer = Peer::authenticate(&second_stream)?;
        assert!(
            sibling_peer.validate(&launch_root).is_err(),
            "same-user sibling borrowed another launch root"
        );
        drop(second);
        drop(first);
        assert!(
            first_peer.validate(&launch_root).is_err(),
            "exited original peer retained relay authority"
        );
        Ok(())
    }

    #[test]
    fn authenticated_upload_lease_ends_on_original_process_exit() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("peer.sock");
        let listener = UnixListener::bind(&path)?;
        let child = child_connect(&path);
        let (mut stream, _) = listener.accept()?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        stream.read_exact(&mut [0])?;
        let peer = Peer::authenticate(&stream)?;
        peer.validate(&Root::current()?)?;

        // Keep the control side open so only the kernel exit event can wake the lease.
        let (control, watch) = UnixStream::pair()?;
        thread::scope(|scope| -> Result<()> {
            let (started, ready) = mpsc::channel();
            let (finished, exited) = mpsc::channel();
            scope.spawn(move || {
                let result = peer.hold_upload_lease(&watch, || {
                    started.send(())?;
                    Ok(())
                });
                let _ = finished.send(result);
            });
            let result = ready.recv_timeout(Duration::from_secs(3));
            drop(child);
            let exit = exited.recv_timeout(Duration::from_secs(3));
            drop(control);
            result?;
            exit?
        })
    }
}
