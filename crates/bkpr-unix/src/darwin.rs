//! The macOS process queries that no maintained crate wraps. All `unsafe` of this crate is here.
use std::io;

/// Read one of `proc_pidinfo`'s structures.
///
/// # Safety
///
/// `T` must be the structure that the kernel fills for `flavor`, and valid for all bytes.
unsafe fn pid_info<T>(pid: i32, flavor: i32) -> io::Result<T> {
    let mut info = std::mem::MaybeUninit::<T>::zeroed();
    let size = size_of::<T>() as i32;
    // SAFETY: the buffer is writable and has the size that is passed with it.
    let count = unsafe { libc::proc_pidinfo(pid, flavor, 0, info.as_mut_ptr().cast(), size) };
    if count <= 0 {
        return Err(io::Error::last_os_error());
    }
    if count != size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "incomplete process information",
        ));
    }
    // SAFETY: the kernel filled it, and the caller vouches for the type.
    Ok(unsafe { info.assume_init() })
}

/// The status, parent, owner, terminal and birth of a process. Fails for other users'.
pub fn process_info(pid: i32) -> io::Result<libc::proc_bsdinfo> {
    // SAFETY: the flavor's own structure, which only holds integers.
    unsafe { pid_info(pid, libc::PROC_PIDTBSDINFO) }
}

/// The number that sets a process apart from earlier and later ones with the same ID.
pub fn pid_version(pid: i32) -> io::Result<u32> {
    const PROC_PIDUNIQIDENTIFIERINFO: i32 = 17;
    /// `proc_uniqidentifierinfo` in XNU's `bsd/sys/proc_info_private.h`.
    #[repr(C)]
    struct Unique {
        uuid: [u8; 16],
        unique: u64,
        parent_unique: u64,
        version: i32,
        original_parent_version: i32,
        reserved: [u64; 2],
    }
    const _: () = assert!(size_of::<Unique>() == 56);
    // SAFETY: the flavor's own structure, which only holds integers.
    let info: Unique = unsafe { pid_info(pid, PROC_PIDUNIQIDENTIFIERINFO) }?;
    Ok(info.version as u32)
}
