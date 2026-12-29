use rustix::event::{PollFd, PollFlags, Timespec};
use smallvec::SmallVec;
use std::{
    io,
    os::fd::AsFd,
    time::{Duration, Instant},
};

/// Descriptors for one [`poll`], when their number varies. Up to 32 need no allocation.
pub type PollSet<'fd> = SmallVec<[PollFd<'fd>; 32]>;

/// The longest wait that every system accepts.
const LONGEST: Duration = Duration::from_millis(i32::MAX as u64);

/// Wait until a descriptor has one of its events, and return how many do. Zero means that
/// `timeout` passed; without one the wait has no limit. No descriptors is a plain wait.
///
/// Hang-ups and errors count as events even if they weren't asked for. A signal handler
/// ends the wait with [`io::ErrorKind::Interrupted`], unlike [`poll_until`]. A timeout
/// never ends early, but macOS rounds it up to a millisecond, and one of more than
/// `i32::MAX` milliseconds (24 days) ends after those.
pub fn poll(fds: &mut [PollFd<'_>], timeout: Option<Duration>) -> io::Result<usize> {
    let timeout = timeout.map(|timeout| {
        let timeout = timeout.min(LONGEST);
        Timespec {
            tv_sec: timeout.as_secs() as _,
            tv_nsec: timeout.subsec_nanos() as _,
        }
    });
    Ok(rustix::event::poll(fds, timeout.as_ref())?)
}

/// Like [`poll`], but waits until `end` and carries on after a signal handler.
pub fn poll_until(fds: &mut [PollFd<'_>], end: Option<Instant>) -> io::Result<usize> {
    poll_in_steps(fds, end, LONGEST)
}

/// [`poll_until`] with waits of at most `step`.
fn poll_in_steps(
    fds: &mut [PollFd<'_>],
    end: Option<Instant>,
    step: Duration,
) -> io::Result<usize> {
    loop {
        let left = end.map(|end| end.saturating_duration_since(Instant::now()));
        match poll(fds, left.map(|left| left.min(step))) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Ok(0) if left.is_some_and(|left| left > step) => {}
            result => return result,
        }
    }
}

/// [`poll`] a single descriptor and return its events: none if `timeout` passed.
pub fn poll_one(
    fd: impl AsFd,
    events: PollFlags,
    timeout: Option<Duration>,
) -> io::Result<PollFlags> {
    let mut fds = [PollFd::new(&fd, events)];
    poll(&mut fds, timeout)?;
    Ok(fds[0].revents())
}

/// Whether a read from `fd` would return at once, or does so within `timeout`: there is
/// data, the other end hung up, or the descriptor failed.
pub fn readable(fd: impl AsFd, timeout: Duration) -> io::Result<bool> {
    Ok(!poll_one(fd, PollFlags::IN, Some(timeout))?.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, os::unix::net::UnixStream};

    const LONG: Duration = Duration::from_secs(10);

    #[test]
    fn a_timeout_never_ends_early() {
        let (silent, _peer) = UnixStream::pair().unwrap();
        for timeout in [
            Duration::ZERO,
            Duration::from_micros(300),
            Duration::from_micros(20_700),
        ] {
            let start = Instant::now();
            assert!(!readable(&silent, timeout).unwrap());
            assert!(start.elapsed() >= timeout, "{timeout:?}");
        }
        let end = Instant::now() + Duration::from_millis(20);
        assert_eq!(poll_until(&mut [], Some(end)).unwrap(), 0);
        assert!(Instant::now() >= end);
        // A deadline in the past still looks once.
        let (ready, mut peer) = UnixStream::pair().unwrap();
        peer.write_all(b"x").unwrap();
        let mut fds = [PollFd::new(&ready, PollFlags::IN)];
        assert_eq!(poll_until(&mut fds, Some(end)).unwrap(), 1);
    }

    #[test]
    fn a_deadline_beyond_the_longest_wait_is_kept() {
        let step = Duration::from_millis(5);
        let end = Instant::now() + step * 5;
        assert_eq!(poll_in_steps(&mut [], Some(end), step).unwrap(), 0);
        assert!(Instant::now() >= end);

        let (ready, mut peer) = UnixStream::pair().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(step * 5);
                peer.write_all(b"x").unwrap();
            });
            let mut fds = [PollFd::new(&ready, PollFlags::IN)];
            let end = Instant::now() + LONG;
            assert_eq!(poll_in_steps(&mut fds, Some(end), step).unwrap(), 1);
        });
    }

    #[test]
    fn the_longest_durations_still_wait() {
        let (ready, mut peer) = UnixStream::pair().unwrap();
        peer.write_all(b"x").unwrap();
        assert!(readable(&ready, Duration::MAX).unwrap());
        assert_eq!(
            poll_one(&ready, PollFlags::IN, None).unwrap(),
            PollFlags::IN
        );
    }

    #[test]
    fn a_hang_up_is_reported_without_asking() {
        let (stream, peer) = UnixStream::pair().unwrap();
        let none = poll_one(&stream, PollFlags::empty(), Some(Duration::ZERO)).unwrap();
        assert!(none.is_empty());
        drop(peer);
        let events = poll_one(&stream, PollFlags::empty(), Some(LONG)).unwrap();
        assert!(events.contains(PollFlags::HUP));
        assert!(!events.contains(PollFlags::IN));
        assert!(readable(&stream, LONG).unwrap());
    }

    #[test]
    fn each_descriptor_gets_its_own_events() {
        let (silent, _peer) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(b"x").unwrap();
        let mut fds = [
            PollFd::new(&silent, PollFlags::IN),
            PollFd::new(&ready, PollFlags::IN | PollFlags::OUT),
        ];
        assert_eq!(poll(&mut fds, Some(LONG)).unwrap(), 1);
        assert!(fds[0].revents().is_empty());
        assert_eq!(fds[1].revents(), PollFlags::IN | PollFlags::OUT);
    }
}
