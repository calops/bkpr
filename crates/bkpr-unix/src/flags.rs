use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use std::{io, os::fd::AsFd};

/// Make reads and writes return `WouldBlock` instead of waiting, and keep the other flags.
///
/// This belongs to the open file, so it also applies to every duplicate of the descriptor,
/// including those that other processes inherited.
pub fn set_nonblocking(fd: impl AsFd) -> io::Result<()> {
    let flags = fcntl_getfl(&fd)?;
    Ok(fcntl_setfl(&fd, flags | OFlags::NONBLOCK)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn nonblocking_reaches_duplicates_and_keeps_other_flags() {
        let (mut reader, _writer) = io::pipe().unwrap();
        set_nonblocking(reader.try_clone().unwrap()).unwrap();
        let error = reader.read(&mut [0]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);

        let (mut reader, mut writer) = io::pipe().unwrap();
        fcntl_setfl(&writer, OFlags::APPEND).unwrap();
        set_nonblocking(&writer).unwrap();
        let flags = fcntl_getfl(&writer).unwrap();
        assert!(flags.contains(OFlags::APPEND | OFlags::NONBLOCK));
        writer.write_all(b"x").unwrap();
        reader.read_exact(&mut [0]).unwrap();
    }
}
