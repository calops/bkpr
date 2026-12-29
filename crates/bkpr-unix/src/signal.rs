use crate::Signal;
use std::io;

/// What a process does with a signal when it has no handler for it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignalAction {
    /// The signal's own default, such as ending the process.
    Default,
    /// Drop the signal. Programs that this process starts inherit that.
    Ignore,
}

/// Set a signal's action for the whole process, replacing any handler. Fails for signals that
/// can't be changed, and for ignoring `CHLD`: the kernel would then reap children on its own,
/// and their IDs could be used again while this process still signals them.
pub fn set_signal_action(signal: Signal, action: SignalAction) -> io::Result<()> {
    let action = match action {
        SignalAction::Default => libc::SIG_DFL,
        SignalAction::Ignore if signal == Signal::CHILD => {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        SignalAction::Ignore => libc::SIG_IGN,
    };
    // SAFETY: neither action is a handler, so no code of this process runs in a signal.
    if unsafe { libc::signal(signal.as_raw(), action) } == libc::SIG_ERR {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_and_impossible_actions_are_refused() {
        assert!(set_signal_action(Signal::CHILD, SignalAction::Ignore).is_err());
        assert!(set_signal_action(Signal::KILL, SignalAction::Ignore).is_err());
    }
}
