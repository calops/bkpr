//! Process-wide signal policy for native harness launches.
//!
//! The handlers are fixed functions over static atomics, so no caller can run code
//! that isn't async-signal-safe inside one.
use anyhow::{Context, Result, bail};
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process, waitid};
use std::{
    ffi::c_int,
    io,
    os::unix::process::CommandExt,
    process::{Child, Command, ExitStatus},
    ptr,
    sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering::SeqCst},
};

/// Terminal interrupts, which the foreground child receives by itself.
const INTERRUPTS: [c_int; 2] = [libc::SIGINT, libc::SIGQUIT];
/// Requests to stop, which only the launcher may receive.
const STOPS: [c_int; 2] = [libc::SIGTERM, libc::SIGHUP];

static INSTALLED: AtomicBool = AtomicBool::new(false);
/// Where a stop signal goes. Positive: the unreaped child's PID. Otherwise there is no
/// child yet, and the negated value has a bit for each stop signal waiting for one.
static TARGET: AtomicI32 = AtomicI32::new(0);
/// Handlers that may still use a PID they read from `TARGET`.
static FORWARDING: AtomicUsize = AtomicUsize::new(0);

/// The only two handlers this process installs.
#[derive(Clone, Copy)]
enum Action {
    /// Do nothing. Unlike an ignored signal, this doesn't carry over to the child.
    Absorb,
    /// Send the signal to the child, or keep it until there is one.
    Forward,
}

extern "C" fn absorb(_signal: c_int) {}

extern "C" fn forward(signal: c_int) {
    FORWARDING.fetch_add(1, SeqCst);
    // The exchange either records the signal before `activate` takes the waiting ones or
    // sees the child, so each signal is sent by exactly one side.
    let child = TARGET
        .fetch_update(SeqCst, SeqCst, |target| {
            (target <= 0).then(|| -(-target | waiting_bit(signal)))
        })
        .err();
    if let Some(child) = child {
        // SAFETY: `kill` is async-signal-safe, and `errno` belongs to this thread. The
        // interrupted code must not see it change.
        unsafe {
            let errno = errno();
            let saved = *errno;
            libc::kill(child, signal);
            *errno = saved;
        }
    }
    FORWARDING.fetch_sub(1, SeqCst);
}

fn waiting_bit(signal: c_int) -> i32 {
    STOPS
        .iter()
        .position(|&stop| stop == signal)
        .map_or(0, |index| 1 << index)
}

/// # Safety
/// The pointer is only valid on the calling thread.
unsafe fn errno() -> *mut c_int {
    // SAFETY: neither call has preconditions; both return the thread's own `errno`.
    #[cfg(target_os = "linux")]
    return unsafe { libc::__errno_location() };
    // SAFETY: as above.
    #[cfg(target_os = "macos")]
    return unsafe { libc::__error() };
}

/// Keeps the launcher alive for its child while installed: terminal interrupts do
/// nothing, and `SIGTERM` and `SIGHUP` go to the child. Drop restores the previous
/// dispositions, so a later launch in this process can install them again.
pub(super) struct Launcher(Vec<(c_int, libc::sigaction)>);

impl Launcher {
    /// Install the handlers. Fails while another launcher has them.
    pub(super) fn install() -> Result<Self> {
        if INSTALLED.swap(true, SeqCst) {
            bail!("a native harness launch already handles this process's signals");
        }
        TARGET.store(0, SeqCst);
        let mut launcher = Self(Vec::with_capacity(4));
        for (signals, action) in [(INTERRUPTS, Action::Absorb), (STOPS, Action::Forward)] {
            for signal in signals {
                let previous = replace_handler(signal, action)
                    .with_context(|| format!("handle signal {signal}"))?;
                launcher.0.push((signal, previous));
            }
        }
        Ok(launcher)
    }

    /// Wait for an unreaped child of this process and reap it. Stop signals that
    /// arrive before it is reaped are forwarded, including earlier ones.
    pub(super) fn wait(&self, child: &mut Child) -> Result<ExitStatus> {
        let pid = Pid::from_child(child);
        deliver(pid, activate(pid));
        // Keep the exited child unreaped until no handler can still signal its number.
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
        let exited = rustix::io::retry_on_intr(|| waitid(WaitId::Pid(pid), options));
        TARGET.store(0, SeqCst);
        while FORWARDING.load(SeqCst) != 0 {
            std::thread::yield_now();
        }
        exited.context("observe managed native harness exit")?;
        child.wait().context("reap managed native harness")
    }
}

/// Send later stop signals to `child`, and return the ones that were waiting for it.
fn activate(child: Pid) -> i32 {
    // A PID in here means the child was already active, so nothing was waiting.
    -TARGET.swap(child.as_raw_nonzero().get(), SeqCst).min(0)
}

fn deliver(child: Pid, waiting: i32) {
    for signal in STOPS {
        if waiting & waiting_bit(signal) != 0
            && let Some(signal) = Signal::from_named_raw(signal)
        {
            let _ = kill_process(child, signal);
        }
    }
}

impl Drop for Launcher {
    fn drop(&mut self) {
        for (signal, previous) in self.0.drain(..).rev() {
            // SAFETY: `previous` is what `sigaction` returned for this signal.
            unsafe { libc::sigaction(signal, &previous, ptr::null_mut()) };
        }
        INSTALLED.store(false, SeqCst);
    }
}

fn replace_handler(signal: c_int, action: Action) -> io::Result<libc::sigaction> {
    let handler: extern "C" fn(c_int) = match action {
        Action::Absorb => absorb,
        Action::Forward => forward,
    };
    // SAFETY: zeroes are valid for both structures, and both handlers are
    // async-signal-safe.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handler as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        let mut previous = std::mem::zeroed();
        match libc::sigaction(signal, &action, &mut previous) {
            0 => Ok(previous),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

/// Ignore terminal interrupts for the rest of this process. Children inherit that
/// unless they are started with [`restore_interrupts_in_child`].
pub(super) fn ignore_interrupts() {
    for signal in INTERRUPTS {
        // SAFETY: ignoring a signal installs no handler.
        unsafe { libc::signal(signal, libc::SIG_IGN) };
    }
}

/// Start `command` with the default actions for terminal interrupts.
pub(super) fn restore_interrupts_in_child(command: &mut Command) {
    restore(command, &INTERRUPTS);
}

/// Start `command` with the default actions for terminal interrupts and stop signals.
pub(super) fn restore_in_child(command: &mut Command) {
    restore(command, &INTERRUPTS);
    restore(command, &STOPS);
}

fn restore(command: &mut Command, signals: &'static [c_int]) {
    // SAFETY: the closure only calls `signal`, which is async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            for &signal in signals {
                if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
}

/// End this process with a signal's default action, as its child ended.
pub(super) fn die_from(signal: c_int) -> ! {
    // SAFETY: `mask` is initialized by `sigemptyset` before use, and the default action
    // installs no handler.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        let mut mask = std::mem::zeroed();
        libc::sigemptyset(&mut mask);
        libc::sigaddset(&mut mask, signal);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &mask, ptr::null_mut());
        libc::raise(signal);
    }
    std::process::exit(128 + signal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::process::getpid;
    use std::{
        io::Read,
        os::unix::process::ExitStatusExt,
        process::{ChildStdout, Stdio},
        time::{Duration, Instant},
    };

    /// Reports readiness as `r` and each stop signal as its trap's letter. It ends on
    /// `HUP`, or with status 99 once the test process is gone. The loop polls because a
    /// shell can miss a trap that is set off just before it blocks in `read`.
    fn child(on_term: &str) -> (Child, ChildStdout) {
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                &format!(
                    "trap '{on_term}' TERM; trap 'printf h; exit 1' HUP; printf r; \
                     while kill -0 $PPID 2>/dev/null; do sleep 0.01; done; exit 99"
                ),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        restore_in_child(&mut command);
        let mut child = command.spawn().unwrap();
        let mut output = child.stdout.take().unwrap();
        assert_eq!(next(&mut output), b'r');
        (child, output)
    }

    fn next(output: &mut ChildStdout) -> u8 {
        let mut byte = [0];
        output.read_exact(&mut byte).unwrap();
        byte[0]
    }

    fn rest(mut output: ChildStdout) -> String {
        let mut text = String::new();
        output.read_to_string(&mut text).unwrap();
        text
    }

    fn raise(signal: Signal) {
        kill_process(getpid(), signal).unwrap();
    }

    fn await_waiting(signals: i32) {
        while TARGET.load(SeqCst) != -signals {
            std::thread::yield_now();
        }
    }

    /// Signals act on the whole process, so each fixture gets its own. One that loses a
    /// signal is killed, which also ends its child.
    fn run_fixture(name: &str) -> ExitStatus {
        let mut fixture = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                &format!("harness::signals::tests::{name}"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = fixture.try_wait().unwrap() {
                return status;
            }
            if Instant::now() >= deadline {
                fixture.kill().unwrap();
                fixture.wait().unwrap();
                panic!("{name} did not finish");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    #[ignore = "own process for consecutive_launches_forward_and_absorb_signals"]
    fn consecutive_launches_fixture() {
        for _ in 0..2 {
            let launcher = Launcher::install().unwrap();
            assert!(Launcher::install().is_err());
            let (mut running, output) = child("printf t; exit 15");
            raise(Signal::INT);
            raise(Signal::QUIT);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    while TARGET.load(SeqCst) <= 0 {
                        std::thread::yield_now();
                    }
                    raise(Signal::TERM);
                });
                assert_eq!(launcher.wait(&mut running).unwrap().code(), Some(15));
            });
            assert_eq!(rest(output), "t");
        }
    }

    #[test]
    fn consecutive_launches_forward_and_absorb_signals() {
        assert!(run_fixture("consecutive_launches_fixture").success());
    }

    #[test]
    #[ignore = "own process for a_stop_signal_is_forwarded_once"]
    fn single_forward_fixture() {
        let launcher = Launcher::install().unwrap();
        // Between publishing the child and sending what waited for it, a new signal
        // belongs to the handler alone.
        let (mut running, mut output) = child("printf t");
        let pid = Pid::from_child(&running);
        let waiting = activate(pid);
        raise(Signal::TERM);
        assert_eq!(next(&mut output), b't');
        deliver(pid, waiting);
        raise(Signal::HUP);
        assert_eq!(launcher.wait(&mut running).unwrap().code(), Some(1));
        assert_eq!(rest(output), "h");

        // Signals that precede the child belong to the launcher alone, and none is lost.
        let (mut early, mut output) = child("printf t");
        let pid = Pid::from_child(&early);
        raise(Signal::TERM);
        await_waiting(waiting_bit(libc::SIGTERM));
        let waiting = activate(pid);
        deliver(pid, waiting);
        assert_eq!(next(&mut output), b't');
        raise(Signal::HUP);
        assert_eq!(launcher.wait(&mut early).unwrap().code(), Some(1));
        assert_eq!(rest(output), "h");

        raise(Signal::HUP);
        raise(Signal::TERM);
        await_waiting(waiting_bit(libc::SIGHUP) | waiting_bit(libc::SIGTERM));
    }

    #[test]
    fn a_stop_signal_is_forwarded_once() {
        assert!(run_fixture("single_forward_fixture").success());
    }

    #[test]
    #[ignore = "own process for dropping_the_launcher_restores_dispositions"]
    fn restored_disposition_fixture() {
        ignore_interrupts();
        drop(Launcher::install().unwrap());
        // Still ignored, as before the launcher.
        raise(Signal::INT);
        // Fatal again, as before the launcher.
        raise(Signal::TERM);
        std::thread::sleep(Duration::from_secs(5));
    }

    #[test]
    fn dropping_the_launcher_restores_dispositions() {
        assert_eq!(
            run_fixture("restored_disposition_fixture").signal(),
            Some(libc::SIGTERM)
        );
    }

    #[test]
    #[ignore = "own process for a_signalled_child_ends_the_launcher_the_same_way"]
    fn die_fixture() {
        ignore_interrupts();
        die_from(libc::SIGINT);
    }

    #[test]
    fn a_signalled_child_ends_the_launcher_the_same_way() {
        assert_eq!(run_fixture("die_fixture").signal(), Some(libc::SIGINT));
    }
}
