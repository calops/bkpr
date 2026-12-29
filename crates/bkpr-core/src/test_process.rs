//! Signals and waits for the processes that tests start, by the IDs those report.
#[cfg(target_os = "linux")]
use rustix::process::{Signal, WaitOptions, kill_process, waitpid};
use rustix::{
    io::Errno,
    process::{Pid, WaitId, WaitIdOptions, test_kill_process, waitid},
};

fn id(pid: i32) -> Pid {
    assert!(pid > 0, "{pid} is not one process");
    Pid::from_raw(pid).unwrap()
}

/// Whether `pid` names a process, which includes one that exited and isn't reaped.
pub(crate) fn exists(pid: i32) -> bool {
    match test_kill_process(id(pid)) {
        Ok(()) => true,
        Err(Errno::SRCH) => false,
        Err(error) => panic!("cannot look for process {pid}: {error}"),
    }
}

/// Signal a process that must exist.
#[cfg(target_os = "linux")]
pub(crate) fn signal(pid: i32, signal: Signal) {
    kill_process(id(pid), signal).unwrap();
}

/// Kill and reap a child, if it is still there.
#[cfg(target_os = "linux")]
pub(crate) fn kill_and_reap(pid: i32) {
    let _ = kill_process(id(pid), Signal::KILL);
    let _ = waitpid(Some(id(pid)), WaitOptions::empty());
}

/// Whether `pid` is a child of this process that isn't reaped yet. Doesn't reap it.
pub(crate) fn is_child(pid: i32) -> bool {
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    match waitid(WaitId::Pid(id(pid)), options) {
        Ok(_) => true,
        Err(Errno::CHILD) => false,
        Err(error) => panic!("cannot wait for process {pid}: {error}"),
    }
}
