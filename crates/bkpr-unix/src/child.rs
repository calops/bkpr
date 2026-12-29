use crate::{Signal, SignalAction, set_signal_action};
use rustix::process::{Resource, Rlimit};
use std::{io, os::unix::process::CommandExt, process::Command};

/// What a new process does to itself before it runs its program. The steps run in the order
/// of the calls, and if one fails, the spawn fails with its error.
///
/// The steps are fixed because only async-signal-safe code may run at that point: another
/// thread can have held any lock, including the allocator's, when this process forked.
pub trait ChildSetup {
    /// Lead a new session, without a controlling terminal, and a new process group.
    fn new_session(&mut self) -> &mut Self;

    /// Limit how far this process and its children can extend a file.
    fn file_size_limit(&mut self, bytes: u64) -> &mut Self;

    /// Give signals their default action, whatever this process does with them.
    fn default_signals(&mut self, signals: &'static [Signal]) -> &mut Self;

    /// Block no signals, whatever the spawning thread blocks.
    #[cfg(target_os = "linux")]
    fn unblocked_signals(&mut self) -> &mut Self;

    /// Be killed when the thread that spawns it exits. Call this in the process that spawns
    /// it: the spawn fails if that process is already gone.
    #[cfg(target_os = "linux")]
    fn die_with_parent(&mut self) -> &mut Self;
}

impl ChildSetup for Command {
    fn new_session(&mut self) -> &mut Self {
        before_exec(self, Step::NewSession)
    }

    fn file_size_limit(&mut self, bytes: u64) -> &mut Self {
        before_exec(self, Step::FileSizeLimit(bytes))
    }

    fn default_signals(&mut self, signals: &'static [Signal]) -> &mut Self {
        before_exec(self, Step::DefaultSignals(signals))
    }

    #[cfg(target_os = "linux")]
    fn unblocked_signals(&mut self) -> &mut Self {
        before_exec(self, Step::UnblockedSignals)
    }

    #[cfg(target_os = "linux")]
    fn die_with_parent(&mut self) -> &mut Self {
        before_exec(self, Step::DieWithParent(rustix::process::getpid()))
    }
}

#[derive(Clone, Copy)]
enum Step {
    NewSession,
    FileSizeLimit(u64),
    DefaultSignals(&'static [Signal]),
    #[cfg(target_os = "linux")]
    UnblockedSignals,
    #[cfg(target_os = "linux")]
    DieWithParent(rustix::process::Pid),
}

impl Step {
    /// Everything here must be async-signal-safe: system calls, without allocation or locks.
    fn run(self) -> io::Result<()> {
        match self {
            Self::NewSession => {
                rustix::process::setsid()?;
            }
            Self::FileSizeLimit(bytes) => {
                let limit = Rlimit {
                    current: Some(bytes),
                    maximum: Some(bytes),
                };
                rustix::process::setrlimit(Resource::Fsize, limit)?;
            }
            Self::DefaultSignals(signals) => {
                for &signal in signals {
                    set_signal_action(signal, SignalAction::Default)?;
                }
            }
            #[cfg(target_os = "linux")]
            Self::UnblockedSignals => nix::sys::signal::SigSet::empty().thread_set_mask()?,
            #[cfg(target_os = "linux")]
            Self::DieWithParent(parent) => {
                rustix::process::set_parent_process_death_signal(Some(Signal::KILL))?;
                // It could have exited before the request, which then never takes effect.
                if rustix::process::getppid() != Some(parent) {
                    return Err(rustix::io::Errno::SRCH.into());
                }
            }
        }
        Ok(())
    }
}

fn before_exec(command: &mut Command, step: Step) -> &mut Command {
    // SAFETY: the closure owns a `Copy` value and only calls `Step::run`, which is
    // async-signal-safe.
    unsafe { command.pre_exec(move || step.run()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::process::Pid;
    #[cfg(target_os = "linux")]
    use std::os::unix::process::ExitStatusExt;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn a_new_session_is_led_by_the_child() {
        let mut child = shell("read line")
            .stdin(std::process::Stdio::piped())
            .new_session()
            .spawn()
            .unwrap();
        let pid = Pid::from_child(&child);
        assert_eq!(rustix::process::getsid(Some(pid)).unwrap(), pid);
        assert_eq!(rustix::process::getpgid(Some(pid)).unwrap(), pid);
        drop(child.stdin.take());
        child.wait().unwrap();
    }

    #[test]
    fn a_failed_step_fails_the_spawn() {
        // The second step finds that the child already leads a session.
        let error = shell("exit 0")
            .new_session()
            .new_session()
            .spawn()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn a_file_cannot_grow_past_the_limit() {
        // Has no name, so nothing is left behind however the test ends.
        let output = tempfile::tempfile().unwrap();
        let status = shell("printf 123456789; printf x")
            .stdout(output.try_clone().unwrap())
            .stderr(std::process::Stdio::null())
            .default_signals(&[Signal::XFSZ])
            .file_size_limit(4)
            .status()
            .unwrap();
        assert!(!status.success());
        assert_eq!(output.metadata().unwrap().len(), 4);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn signals_reach_a_child_of_a_thread_that_blocks_them() {
        std::thread::spawn(|| {
            use nix::sys::signal::{SigSet, Signal::SIGTERM};
            let mut blocked = SigSet::empty();
            blocked.add(SIGTERM);
            blocked.thread_block().unwrap();
            let script = "kill -TERM $$; exit 0";
            assert_eq!(shell(script).status().unwrap().code(), Some(0));
            let status = shell(script).unblocked_signals().status().unwrap();
            assert_eq!(status.signal(), Some(libc::SIGTERM));
        })
        .join()
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_child_dies_with_the_thread_that_spawned_it() {
        // `exec` leaves no second process that could outlive the shell. If the signal never
        // comes, the child ends on its own and the status is wrong.
        let mut child =
            std::thread::spawn(|| shell("exec sleep 5").die_with_parent().spawn().unwrap())
                .join()
                .unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));

        // Not a child of the recorded process: as if that one had exited in between.
        let mut orphan = shell("exit 0");
        before_exec(&mut orphan, Step::DieWithParent(Pid::INIT));
        let error = orphan.spawn().unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ESRCH));
    }
}
