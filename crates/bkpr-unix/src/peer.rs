use std::{
    io,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    os::unix::net::UnixStream,
    time::Duration,
};

/// One answer from the kernel about which process of this user is at the other end of a Unix
/// connection. The process can exit at any time, and its ID can then be used again.
///
/// Linux recorded it when the connection was made. macOS looks it up on each call: it is the
/// live process that last used the other end, so two calls can name different processes. Keep
/// one answer together with everything derived from it, and compare later answers with it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PeerCredentials {
    /// The process ID, always positive.
    pub pid: i32,
    /// The effective user ID, always that of this process.
    pub uid: u32,
    /// Tells apart the processes that use the same ID, see [`pid_version`](crate::pid_version).
    #[cfg(target_os = "macos")]
    pub version: u32,
}

impl PeerCredentials {
    /// Ask the kernel about the peer. Fails for another user's process, for one that has no
    /// ID here, and on systems other than Linux and macOS.
    pub fn of(stream: &UnixStream) -> io::Result<Self> {
        let peer = platform::credentials(stream)?;
        if peer.pid <= 0 || peer.uid != rustix::process::geteuid().as_raw() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the peer is not a visible process of this user",
            ));
        }
        Ok(peer)
    }
}

/// Becomes readable when one process exits, even if its ID is used again or others hold its
/// descriptors.
#[derive(Debug)]
pub struct ExitWitness(OwnedFd);

impl ExitWitness {
    /// Watch the process that has this ID now. Check its birth afterwards: the ID can have
    /// changed hands before. Fails on systems other than Linux and macOS.
    pub fn observe(pid: i32) -> io::Result<Self> {
        if pid <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not the ID of one process",
            ));
        }
        platform::observe(pid).map(Self)
    }

    /// Watch the process that made the other end of the connection, never a later one with
    /// its ID. Fails on kernels without `SO_PEERPIDFD`: there is no safe substitute.
    #[cfg(target_os = "linux")]
    pub fn of_peer(stream: &UnixStream) -> io::Result<Self> {
        use nix::sys::socket::{getsockopt, sockopt::PeerPidfd};
        Ok(Self(getsockopt(stream, PeerPidfd)?))
    }

    /// Whether the process still runs. A check that fails counts as an exit.
    pub fn is_alive(&self) -> bool {
        matches!(crate::readable(&self.0, Duration::ZERO), Ok(false))
    }
}

impl AsFd for ExitWitness {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use nix::sys::socket::{getsockopt, sockopt};
    use rustix::process::{Pid, PidfdFlags, pidfd_open};

    pub(super) fn credentials(stream: &UnixStream) -> io::Result<PeerCredentials> {
        let peer = getsockopt(stream, sockopt::PeerCredentials)?;
        Ok(PeerCredentials {
            pid: peer.pid(),
            uid: peer.uid(),
        })
    }

    pub(super) fn observe(pid: i32) -> io::Result<OwnedFd> {
        let pid = Pid::from_raw(pid).ok_or(io::ErrorKind::InvalidInput)?;
        Ok(pidfd_open(pid, PidfdFlags::empty())?)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use nix::sys::{
        event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue},
        socket::{getsockopt, sockopt},
    };

    pub(super) fn credentials(stream: &UnixStream) -> io::Result<PeerCredentials> {
        // The order of `audit_token_to_euid` and its siblings in the BSM library.
        let [_, uid, _, _, _, pid, _, version] = getsockopt(stream, sockopt::LocalPeerToken)?.val;
        Ok(PeerCredentials {
            pid: pid as i32,
            uid,
            version,
        })
    }

    pub(super) fn observe(pid: i32) -> io::Result<OwnedFd> {
        let queue = Kqueue::new()?;
        rustix::io::fcntl_setfd(&queue, rustix::io::FdFlags::CLOEXEC)?;
        let exit = KEvent::new(
            pid as usize,
            EventFilter::EVFILT_PROC,
            EvFlags::EV_ADD | EvFlags::EV_ONESHOT,
            FilterFlag::NOTE_EXIT,
            0,
            0,
        );
        // Without room for events this only registers, and doesn't wait.
        queue.kevent(&[exit], &mut [], None)?;
        Ok(queue.into())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    use super::*;

    pub(super) fn credentials(_: &UnixStream) -> io::Result<PeerCredentials> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn observe(_: i32) -> io::Result<OwnedFd> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn a_connection_names_the_process_that_made_it() {
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let peer = PeerCredentials::of(&ours).unwrap();
        assert_eq!(peer.pid, std::process::id() as i32);
        assert_eq!(peer.uid, rustix::process::geteuid().as_raw());
        #[cfg(target_os = "macos")]
        assert_eq!(peer.version, crate::pid_version(peer.pid).unwrap());
        #[cfg(target_os = "linux")]
        assert!(ExitWitness::of_peer(&ours).unwrap().is_alive());
    }

    #[test]
    fn a_witness_reports_the_exit_before_and_after_the_reap() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "read line; exit 0"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let witness = ExitWitness::observe(child.id() as i32).unwrap();
        assert!(witness.is_alive());
        drop(child.stdin.take());
        assert!(crate::readable(&witness, Duration::from_secs(5)).unwrap());
        assert!(!witness.is_alive());
        assert!(child.wait().unwrap().success());
        assert!(!witness.is_alive());
    }

    #[test]
    fn a_witness_needs_the_id_of_one_process() {
        for pid in [0, -1, i32::MIN] {
            let error = ExitWitness::observe(pid).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{pid}");
        }
    }

    #[test]
    fn witnesses_are_not_inherited_by_new_programs() {
        let witness = ExitWitness::observe(std::process::id() as i32).unwrap();
        #[cfg(target_os = "linux")]
        let peer = {
            let (ours, _theirs) = UnixStream::pair().unwrap();
            ExitWitness::of_peer(&ours).unwrap()
        };
        for witness in [
            &witness,
            #[cfg(target_os = "linux")]
            &peer,
        ] {
            let flags = rustix::io::fcntl_getfd(witness).unwrap();
            assert!(flags.contains(rustix::io::FdFlags::CLOEXEC));
        }
    }
}
