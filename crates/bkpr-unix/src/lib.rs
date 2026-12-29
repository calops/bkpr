//! Typed Unix process contracts shared by Bkpr's host and command-line programs.
#![forbid(unsafe_code)]

mod poll;
mod process_group;

pub use poll::{PollSet, poll, poll_one, poll_until, readable};
pub use process_group::ProcessGroup;
/// What [`poll`] waits for.
pub use rustix::event::{PollFd, PollFlags};
/// Signals accepted by [`ProcessGroup::signal`].
pub use rustix::process::Signal;
