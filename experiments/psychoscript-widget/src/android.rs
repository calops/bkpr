//! Only loaded by the isolated widget service, never by the main Android app process.
use std::{
    ffi::c_void,
    fs::File,
    io::BufReader,
    os::fd::{FromRawFd, OwnedFd, RawFd},
};

mod lock;

/// Runs one widget after locking all threads in its isolated process. Takes both pipe
/// descriptors even on error. Returns 0 on EOF, 1 on lock failure, or 2 on protocol/I/O failure.
///
/// # Safety
/// Call once per widget service process with two distinct, valid detached descriptors.
#[unsafe(no_mangle)]
unsafe extern "system" fn Java_dev_bkpr_android_WidgetNative_serve(
    _env: *mut c_void,
    _class: *mut c_void,
    input: RawFd,
    output: RawFd,
) -> i32 {
    // SAFETY: the Java service detaches and transfers sole ownership of both descriptors.
    let [input, output] = [input, output].map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
    // SAFETY: only changes this isolated process's signal disposition. Write then reports EPIPE.
    let pipe_signal = unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    if pipe_signal == libc::SIG_ERR || lock::enter().is_err() {
        return 1;
    }
    match crate::serve::serve(BufReader::new(File::from(input)), File::from(output)) {
        Ok(()) => 0,
        Err(_) => 2,
    }
}

/// Terminates the entire isolated service process without waiting for its widget worker.
#[unsafe(no_mangle)]
extern "system" fn Java_dev_bkpr_android_WidgetNative_leave(
    _env: *mut c_void,
    _class: *mut c_void,
) {
    // SAFETY: a plain exit status. This never runs Java or Rust shutdown callbacks.
    unsafe { libc::_exit(0) }
}
