//! Typed Unix process, peer and descriptor contracts shared by Bkpr's programs.
#![cfg_attr(not(target_os = "macos"), forbid(unsafe_code))]
#![deny(unsafe_code)]

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod darwin;
mod flags;
mod peer;
mod poll;
mod process_group;

#[cfg(target_os = "macos")]
pub use darwin::{pid_version, process_info};
pub use flags::set_nonblocking;
pub use peer::{ExitWitness, PeerCredentials};
pub use poll::{PollSet, poll, poll_one, poll_until, readable};
pub use process_group::ProcessGroup;
/// What [`poll`] waits for.
pub use rustix::event::{PollFd, PollFlags};
/// Signals accepted by [`ProcessGroup::signal`].
pub use rustix::process::Signal;
