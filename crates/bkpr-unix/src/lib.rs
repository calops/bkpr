//! Typed Unix process, peer and descriptor contracts shared by Bkpr's programs.

#[expect(unsafe_code, reason = "`pre_exec` has no safe form")]
mod child;
#[cfg(target_os = "macos")]
#[expect(unsafe_code, reason = "no maintained crate wraps these queries")]
mod darwin;
mod flags;
mod peer;
mod poll;
mod process_group;
#[expect(unsafe_code, reason = "`signal` has no safe form")]
mod signal;

pub use child::ChildSetup;
#[cfg(target_os = "macos")]
pub use darwin::{
    executable_path, pid_version, process_info, raw_arguments, short_process_info, user_pids,
    working_directory,
};
pub use flags::set_nonblocking;
pub use peer::{ExitWitness, PeerCredentials};
pub use poll::{PollSet, poll, poll_one, poll_until, readable};
pub use process_group::ProcessGroup;
/// What [`poll`] waits for.
pub use rustix::event::{PollFd, PollFlags};
/// Signals accepted by [`ProcessGroup::signal`].
pub use rustix::process::Signal;
pub use signal::{SignalAction, set_signal_action};
