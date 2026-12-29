//! What a signal handler does to a wait. It has no test harness, so that nothing else runs in
//! the process that gets the signals.

use bkpr_unix::{poll, poll_until};
use nix::sys::{
    pthread::{pthread_kill, pthread_self},
    signal::Signal,
};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(10);

fn main() {
    let handled = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGUSR1, handled.clone()).unwrap();
    let waiting = pthread_self();
    let done = AtomicBool::new(false);
    let (interrupted, result, end, ended) = thread::scope(|scope| {
        // The scope ends after this thread, so the waiting one is always there to signal.
        scope.spawn(|| {
            let limit = Instant::now() + 2 * LIMIT;
            while !done.load(Ordering::Relaxed) && Instant::now() < limit {
                pthread_kill(waiting, Signal::SIGUSR1).unwrap();
                thread::sleep(Duration::from_millis(10));
            }
        });
        let interrupted = poll(&mut [], Some(LIMIT));
        let end = Instant::now() + Duration::from_millis(200);
        handled.store(false, Ordering::Relaxed);
        let result = poll_until(&mut [], Some(end));
        let ended = Instant::now();
        done.store(true, Ordering::Relaxed);
        (interrupted, result, end, ended)
    });
    let error = interrupted.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert!(handled.load(Ordering::Relaxed), "no signal during the wait");
    assert_eq!(result.unwrap(), 0);
    assert!(ended >= end, "a signal ended the wait early");
}
