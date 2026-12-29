use super::*;
use bkpr_unix::{ExitWitness, PeerCredentials, PollFd, PollFlags};

/// The owner's kernel lifetime is retained independently of inherited sockets.
/// All three fields describe the one process that was authenticated.
pub(crate) struct ClientOwner {
    peer: crate::harness::Peer,
    credentials: PeerCredentials,
    exit: ExitWitness,
}
impl ClientOwner {
    pub(crate) fn authenticate(stream: &UnixStream) -> Result<Self> {
        let first = AuthenticatedPeer::of(stream)?;
        #[cfg(target_os = "linux")]
        let exit = first.exit;
        #[cfg(not(target_os = "linux"))]
        let exit = {
            let exit =
                ExitWitness::observe(first.peer.pid).context("observing client owner exit")?;
            // The witness has whatever process used the ID when it was opened. The peer was
            // that process only if it is still the same one now.
            let checked = AuthenticatedPeer::of(stream)?;
            anyhow::ensure!(
                checked.credentials == first.credentials && checked.peer == first.peer,
                "client owner changed during registration"
            );
            exit
        };
        anyhow::ensure!(exit.is_alive(), "client owner exited during registration");
        Ok(Self {
            peer: first.peer,
            credentials: first.credentials,
            exit,
        })
    }
    pub(crate) fn is_alive(&self) -> bool {
        self.exit.is_alive()
    }
    /// Check that the retained owner is alive and is the process at the other end of this
    /// connection. Runs for every request, so it doesn't look up the process.
    pub(crate) fn validate(&self, stream: &UnixStream) -> Result<()> {
        let credentials = PeerCredentials::of(stream).context("client Unix peer credentials")?;
        anyhow::ensure!(
            credentials == self.credentials && self.is_alive(),
            "client authority belongs to a different or exited process"
        );
        Ok(())
    }

    pub(crate) fn ensure_external_to_daemon(&self) -> Result<()> {
        let process = self.peer.current()?;
        check_external_ancestry(
            process.pid,
            process.parent,
            std::process::id() as i32,
            crate::harness_process::parent_pid,
        )?;
        anyhow::ensure!(
            self.peer.current()?.parent == process.parent && self.is_alive(),
            "channel client owner or ancestry changed"
        );
        Ok(())
    }
}

fn check_external_ancestry(
    mut pid: i32,
    mut parent: i32,
    daemon: i32,
    lookup_parent: impl Fn(i32) -> Result<Option<i32>>,
) -> Result<()> {
    for _ in 0..128 {
        anyhow::ensure!(
            pid != daemon && parent != daemon,
            "daemon-owned processes cannot act as the channel user"
        );
        if pid == 1 || parent == 1 {
            return Ok(());
        }
        anyhow::ensure!(parent > 0, "cannot verify channel client process ancestry");
        pid = parent;
        parent = lookup_parent(pid)?.context("cannot verify channel client process ancestry")?;
    }
    anyhow::bail!("channel client process ancestry exceeds bound")
}

pub(crate) fn send_lifetime_event(stream: &UnixStream, bytes: &[u8]) -> bool {
    // Never wait for a displaced frontend's reader, including a stopped process.
    #[cfg(target_os = "macos")]
    {
        let enabled = 1_i32;
        if unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&enabled as *const i32).cast(),
                std::mem::size_of::<i32>() as libc::socklen_t,
            )
        } != 0
        {
            return false;
        }
    }
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
    #[cfg(not(target_os = "linux"))]
    let flags = libc::MSG_DONTWAIT;
    let sent = unsafe {
        libc::send(
            stream.as_raw_fd(),
            bytes.as_ptr().cast(),
            bytes.len(),
            flags,
        )
    };
    sent == bytes.len() as isize
}

pub(crate) fn lifetime_connected(stream: &UnixStream) -> bool {
    // A lifetime stream accepts no traffic after registration; readiness means
    // either EOF or a protocol violation, neither can authorize takeover.
    matches!(bkpr_unix::readable(stream, Duration::ZERO), Ok(false))
}

pub(super) fn watch_client(
    stream: &UnixStream,
    registry: &Registry,
    client: &Arc<crate::registry::sessions::ClientLease>,
) {
    let reason = loop {
        if client.detached() {
            return;
        }
        let mut descriptors = [
            PollFd::new(stream, PollFlags::IN),
            PollFd::new(&client.owner().exit, PollFlags::IN),
        ];
        match bkpr_unix::poll(&mut descriptors, None) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break "disconnected",
        }
        if !descriptors[1].revents().is_empty() {
            break "owner_exited";
        }
        if !descriptors[0].revents().is_empty() {
            // This is a watch-only stream: EOF or unsolicited bytes end its lease.
            break "disconnected";
        }
    };
    registry.detach_client(client, reason);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn an_owner_accepts_only_its_own_live_process() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let mut owner = ClientOwner::authenticate(&stream).unwrap();
        assert_eq!(owner.peer.pid, owner.credentials.pid);
        assert_eq!(owner.peer.pid, std::process::id() as i32);
        owner.validate(&stream).unwrap();

        let own = owner.credentials;
        owner.credentials.pid += 1;
        assert!(owner.validate(&stream).is_err());
        owner.credentials = own;
        #[cfg(target_os = "macos")]
        {
            owner.credentials.version += 1;
            assert!(owner.validate(&stream).is_err());
            owner.credentials = own;
        }

        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "read line"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        owner.exit = ExitWitness::observe(child.id() as i32).unwrap();
        owner.validate(&stream).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(owner.validate(&stream).is_err());
    }

    #[test]
    fn channel_ancestry_accepts_external_peer_through_foreign_uid_parent() {
        // The peer is already authenticated; the foreign login parent contributes
        // only its kernel-observed parent PID, never an authenticated Process.
        check_external_ancestry(42, 7, 18, |pid| {
            assert_eq!(pid, 7);
            Ok(Some(1))
        })
        .unwrap();
    }

    #[test]
    fn channel_ancestry_rejects_daemon_at_pid_one() {
        let denied = check_external_ancestry(42, 7, 1, |pid| {
            assert_eq!(pid, 7);
            Ok(Some(1))
        })
        .unwrap_err();
        assert!(
            denied
                .to_string()
                .contains("daemon-owned processes cannot act as the channel user")
        );
    }

    #[test]
    fn channel_ancestry_rejects_unknown_or_unbounded_topology() {
        assert!(check_external_ancestry(42, 0, 18, |_| unreachable!()).is_err());
        assert!(check_external_ancestry(42, 7, 18, |_| Ok(None)).is_err());
        assert!(check_external_ancestry(42, 7, 18, |_| Ok(Some(7))).is_err());
    }
}
