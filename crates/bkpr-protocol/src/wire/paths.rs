//! Paths are native raw bytes, never lossy display text or JSON path adapters.
use anyhow::Result;
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};

pub(super) fn path_bytes(path: &Path) -> Result<Cow<'_, [u8]>> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(Cow::Borrowed(path.as_os_str().as_bytes()))
    }
    #[cfg(not(unix))]
    {
        Ok(Cow::Borrowed(
            path.to_str()
                .ok_or_else(|| anyhow::anyhow!("path is not UTF-8 on this platform"))?
                .as_bytes(),
        ))
    }
}
pub(super) fn path_ref(bytes: &[u8]) -> Result<&Path> {
    #[cfg(unix)]
    {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        Ok(Path::new(OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        Ok(Path::new(std::str::from_utf8(bytes)?))
    }
}

pub(super) fn read_path(bytes: &[u8]) -> Result<PathBuf> {
    Ok(path_ref(bytes)?.to_owned())
}
