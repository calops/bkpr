//! Typed Unix process contracts shared by Bkpr's host and command-line programs.
#![forbid(unsafe_code)]

mod process_group;

pub use process_group::ProcessGroup;
/// Signals accepted by [`ProcessGroup::signal`].
pub use rustix::process::Signal;
