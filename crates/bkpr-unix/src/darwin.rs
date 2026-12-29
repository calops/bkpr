//! The macOS process queries that no maintained crate wraps.
use std::{ffi::OsString, io, os::unix::ffi::OsStringExt, path::PathBuf};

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

/// The status and parent of a process. Unlike [`process_info`], it also works for other users'.
pub fn short_process_info(pid: i32) -> io::Result<libc::proc_bsdshortinfo> {
    // SAFETY: the flavor's own structure, which only holds integers.
    unsafe { pid_info(pid, libc::PROC_PIDT_SHORTBSDINFO) }
}

/// The current directory of a process, or an empty path if it has none.
pub fn working_directory(pid: i32) -> io::Result<PathBuf> {
    const _: () = assert!(size_of::<libc::proc_vnodepathinfo>() == 2 * (152 + 1024));
    // SAFETY: the flavor's own structure, which only holds integers.
    let paths: libc::proc_vnodepathinfo = unsafe { pid_info(pid, libc::PROC_PIDVNODEPATHINFO) }?;
    let field = paths.pvi_cdir.vip_path.as_flattened();
    let end = field.iter().position(|&byte| byte == 0);
    let path = &field[..end.unwrap_or(field.len())];
    let path = path.iter().map(|&byte| byte as u8).collect();
    Ok(OsString::from_vec(path).into())
}

/// The path of the program that a process runs.
pub fn executable_path(pid: i32) -> io::Result<PathBuf> {
    let mut bytes = [0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer is writable and has the size that is passed with it.
    let count = unsafe { libc::proc_pidpath(pid, bytes.as_mut_ptr().cast(), bytes.len() as u32) };
    if count <= 0 {
        return Err(io::Error::last_os_error());
    }
    let end = bytes.iter().position(|&byte| byte == 0);
    let path = &bytes[..end.unwrap_or(bytes.len())];
    Ok(OsString::from_vec(path.to_vec()).into())
}

/// Fill `pids` with a user's processes and return how many there are. If that is all of
/// `pids`, there can be more. Unused entries can be 0.
pub fn user_pids(uid: u32, pids: &mut [i32]) -> io::Result<usize> {
    /// `PROC_UID_ONLY` in XNU's `bsd/sys/proc_info.h`.
    const PROC_UID_ONLY: u32 = 4;
    let size = size_of_val(pids).try_into().unwrap_or(i32::MAX);
    // SAFETY: the buffer is writable and at least as large as the size passed with it.
    let bytes = unsafe { libc::proc_listpids(PROC_UID_ONLY, uid, pids.as_mut_ptr().cast(), size) };
    if bytes <= 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(bytes as usize / size_of::<i32>())
}

/// Copy a process's argument count, program, arguments and environment to `buffer` as the
/// kernel stores them (`KERN_PROCARGS2`), and return the length. If that is all of `buffer`,
/// there can be more.
pub fn raw_arguments(pid: i32, buffer: &mut [u8]) -> io::Result<usize> {
    let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size = buffer.len();
    // SAFETY: the name has the length that is passed with it, and so has the writable buffer.
    let result = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            name.len() as u32,
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(size)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_describe_this_process() {
        let pid = std::process::id() as i32;
        let parent = std::os::unix::process::parent_id();
        let uid = rustix::process::geteuid().as_raw();
        let info = process_info(pid).unwrap();
        assert_eq!((info.pbi_ppid, info.pbi_uid), (parent, uid));
        let short = short_process_info(pid).unwrap();
        assert_eq!((short.pbsi_pid, short.pbsi_ppid), (pid as u32, parent));

        let canonical = |path: PathBuf| path.canonicalize().unwrap();
        let program = std::env::current_exe().unwrap();
        assert_eq!(canonical(executable_path(pid).unwrap()), canonical(program));
        let directory = std::env::current_dir().unwrap();
        assert_eq!(
            canonical(working_directory(pid).unwrap()),
            canonical(directory)
        );

        let mut pids = vec![0; 32768];
        let count = user_pids(uid, &mut pids).unwrap();
        assert!(pids[..count].contains(&pid));
        let mut arguments = vec![0; 1024 * 1024];
        assert!(raw_arguments(pid, &mut arguments).unwrap() > 4);
        let count = i32::from_ne_bytes(arguments[..4].try_into().unwrap());
        assert_eq!(count as usize, std::env::args_os().count());
    }
}
