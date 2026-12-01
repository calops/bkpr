use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use bkpr_protocol::bulk::MAX_BYTES as MAX_LENGTH;
use bkpr_protocol::channels::MANAGED_ARTIFACT_MARKER;
use sha2::{Digest, Sha256};

use super::TransferCancellation;

const CACHE_BUDGET: CacheBudget = CacheBudget {
    bytes: 2 * MAX_LENGTH,
    entries: 32,
};
const OPEN_PROTECTION: Duration = Duration::from_secs(5 * 60);
const CACHE_INCOMING: &CStr = c".incoming";
const CACHE_PROTECTION: &CStr = c".open-protection";
const PAYLOAD: &CStr = c"payload";
const DIRECTORY_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
const SHA256_HEX_LEN: usize = 64;
const CACHE_NAME_BYTES: usize = 255;

/// Metadata captured at file selection, used to reject a changed source at Send.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceStamp {
    identity: (u64, u64),
    length: u64,
    mode: u32,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl SourceStamp {
    /// Inspect a file without opening it. Rejects symlinks, non-regular files and files over 1 GiB.
    pub fn select(path: &Path) -> Result<Self> {
        Self::from_metadata(&fs::symlink_metadata(path).context("inspect attachment path")?)
    }

    /// Returns the selected file's byte length.
    pub fn len(&self) -> u64 {
        self.length
    }

    /// Returns whether the selected file has no bytes.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn from_metadata(metadata: &Metadata) -> Result<Self> {
        ensure!(
            metadata.is_file(),
            "attachment source is not a regular file"
        );
        check_length(metadata.len())?;
        Ok(Self {
            identity: identity(metadata),
            length: metadata.len(),
            mode: metadata.mode(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

/// A regular attachment source with an admitted identity, size and change timestamps.
#[derive(Debug)]
pub struct Source {
    pub(super) file: File,
    path: Option<PathBuf>,
    stamp: SourceStamp,
}

impl Source {
    /// Byte length of the checked regular file at admission.
    pub fn len(&self) -> u64 {
        self.stamp.len()
    }

    /// Whether the admitted file is empty.
    pub fn is_empty(&self) -> bool {
        self.stamp.is_empty()
    }

    /// Opens a regular local file without following a final symlink or blocking on a FIFO.
    /// Rejects changes during admission and files over 1 GiB.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_admitted(path, SourceStamp::select(path)?)
    }

    /// Opens a previously selected local file only if its path and descriptor still match the stamp.
    pub fn open_selected(path: &Path, stamp: &SourceStamp) -> Result<Self> {
        let current = SourceStamp::select(path)?;
        ensure!(
            &current == stamp,
            "attachment source changed since selection"
        );
        Self::open_admitted(path, current)
    }

    fn open_admitted(path: &Path, stamp: SourceStamp) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .context("open attachment source")?;
        let source = Self {
            file,
            path: Some(path.to_owned()),
            stamp,
        };
        source.verify()?;
        Ok(source)
    }

    /// Takes ownership of a regular file descriptor up to 1 GiB, such as an unlinked private spool.
    /// Verification for this source checks the descriptor, not a pathname.
    pub fn from_file(file: File) -> Result<Self> {
        let stamp = SourceStamp::from_metadata(&file.metadata()?)?;
        Ok(Self {
            file,
            path: None,
            stamp,
        })
    }

    pub(super) fn reusable_for_open(&self, display_name: &str) -> Result<bool> {
        let metadata = self.file.metadata()?;
        let actual = self.path.as_deref().and_then(open_extension);
        let expected = open_extension(Path::new(display_name));
        Ok(private_regular_file(&metadata)
            && self.stamp.mode & 0o222 == 0
            && match (actual, expected) {
                (Some(actual), Some(expected)) => actual.eq_ignore_ascii_case(expected),
                (None, None) => true,
                _ => false,
            })
    }

    pub(super) fn verified_path(&self) -> Result<&Path> {
        self.verify()?;
        self.path.as_deref().context("attachment has no Open path")
    }

    /// Rejects descriptor changes and, for a selected path, a changed or replaced entry.
    pub(super) fn verify(&self) -> Result<()> {
        ensure!(
            SourceStamp::from_metadata(&self.file.metadata()?)? == self.stamp
                && match &self.path {
                    Some(path) => SourceStamp::select(path)? == self.stamp,
                    None => true,
                },
            "attachment source changed"
        );
        Ok(())
    }

    /// Copies the admitted bytes from the start and rejects changes across the copy.
    pub(super) fn copy_to(
        &mut self,
        output: &mut impl Write,
        cancel: &TransferCancellation<'_>,
    ) -> Result<[u8; 32]> {
        self.checked_copy(cancel, |file, len| copy_and_hash(file, len, output, cancel))
    }

    /// Copies the exact checked source into a private spool without copying permissions.
    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn snapshot_to(
        &mut self,
        output: &mut File,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        let cancel = TransferCancellation::new(cancel);
        self.checked_copy(&cancel, |file, len| {
            copy_bytes(file, len, &mut *output, &cancel, |_| {})
        })
    }

    fn checked_copy<T>(
        &mut self,
        cancel: &TransferCancellation<'_>,
        copy: impl FnOnce(&mut File, u64) -> Result<T>,
    ) -> Result<T> {
        self.verify()?;
        let copied = copy(&mut self.file, self.stamp.len())?;
        self.verify()?;
        check_cancel(cancel)?;
        Ok(copied)
    }
}

/// Holds the managed directory's identity even if its pathname changes.
pub(super) struct ProtectedDirectory(File);

pub(super) fn protected_directory(path: &Path) -> Result<ProtectedDirectory> {
    open_directory(path)
        .map(ProtectedDirectory)
        .context("open managed attachment directory")
}

/// Checks a no-overwrite destination before starting a transfer, without following its leaf.
pub(super) fn check_download_available(dest: &Path) -> Result<()> {
    let (directory, name) = open_download_destination(dest)?;
    directory.check_download_directory()?;
    check_no_clobber(&directory.file, &name)
}

/// Receives verified bytes into a private sibling and publishes them atomically.
/// The receiver must stop at the declared length and return the digest of what it wrote.
/// Existing destinations are replaced only with consent. A same-host caller pins the
/// authorized artifact's parent before opening the source and passes the guard here.
pub(super) fn download(
    destination: &Path,
    protected_directory: Option<&ProtectedDirectory>,
    overwrite: bool,
    length: u64,
    digest: [u8; 32],
    cancel: &TransferCancellation<'_>,
    receive: impl FnOnce(&mut File) -> Result<[u8; 32]>,
) -> Result<PathBuf> {
    check_length(length)?;
    check_cancel(cancel)?;
    let (directory, name) = open_download_destination(destination)?;
    directory.check_download_directory()?;
    if let Some(protected) = protected_directory {
        ensure!(
            identity(&directory.file.metadata()?) != identity(&protected.0.metadata()?),
            "cannot Download into the managed attachment directory"
        );
    }
    let policy = if overwrite {
        Publish::Overwrite
    } else {
        Publish::NoClobber
    };
    store(&directory, &name, policy, length, digest, cancel, receive).map(|stored| stored.path)
}

fn open_download_destination(destination: &Path) -> Result<(Directory, CString)> {
    // Path::file_name discards trailing slashes and `/.`, which require a directory.
    let name = destination
        .as_os_str()
        .as_bytes()
        .rsplit(|&byte| byte == b'/')
        .next()
        .filter(|name| !matches!(*name, b"" | b"." | b".."))
        .context("missing download filename")?;
    let name = CString::new(name).context("invalid download filename")?;
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = fs::canonicalize(parent).map_err(|error| {
        let context = if error.kind() == io::ErrorKind::NotFound {
            "download directory does not exist; create it on this client or choose another path"
        } else {
            "resolve download directory"
        };
        anyhow::Error::new(error).context(context)
    })?;
    let directory = Directory::open(parent)?;
    Ok((directory, name))
}

/// Return a verified, non-executable cache copy for a currently authorized Open.
/// The caller supplies the handler pathname hint separately from the contents.
/// On a miss `receive` returns the digest of the bytes it wrote.
pub(super) fn cache_verified(
    cache_root: &Path,
    display_name: &str,
    length: u64,
    digest: [u8; 32],
    cancel: &TransferCancellation<'_>,
    receive: impl FnOnce(&mut File) -> Result<[u8; 32]>,
) -> Result<Source> {
    cache_verified_with_budget(
        cache_root,
        CACHE_BUDGET,
        display_name,
        length,
        digest,
        cancel,
        receive,
    )
}

fn check_length(length: u64) -> Result<()> {
    ensure!(length <= MAX_LENGTH, "attachment exceeds 1 GiB");
    Ok(())
}

fn check_cancel(cancel: &TransferCancellation<'_>) -> Result<()> {
    ensure!(!cancel.is_cancelled(), "attachment transfer cancelled");
    Ok(())
}

fn copy_and_hash(
    file: &mut File,
    remaining: u64,
    output: impl Write,
    cancel: &TransferCancellation<'_>,
) -> Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    copy_bytes(file, remaining, output, cancel, |chunk| {
        hasher.update(chunk)
    })?;
    Ok(hasher.finalize().into())
}

fn copy_bytes(
    file: &mut File,
    mut remaining: u64,
    mut output: impl Write,
    cancel: &TransferCancellation<'_>,
    mut consume: impl FnMut(&[u8]),
) -> Result<()> {
    check_cancel(cancel)?;
    let mut buffer = [0; 64 * 1024];
    file.rewind()?;
    while remaining != 0 {
        check_cancel(cancel)?;
        let count = remaining.min(buffer.len() as u64) as usize;
        let chunk = &mut buffer[..count];
        file.read_exact(chunk).context("read attachment bytes")?;
        output.write_all(chunk).context("write attachment bytes")?;
        consume(chunk);
        remaining -= count as u64;
    }
    check_cancel(cancel)?;
    loop {
        match file.read(&mut buffer[..1]) {
            Ok(0) => break,
            Ok(_) => anyhow::bail!("attachment source contains more bytes than declared"),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).context("check attachment source EOF"),
        }
    }
    check_cancel(cancel)?;
    Ok(())
}

fn identity(metadata: &Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(DIRECTORY_FLAGS)
        .open(path)
}

struct Directory {
    path: PathBuf,
    file: File,
}

impl Directory {
    fn open(path: PathBuf) -> Result<Self> {
        let file = open_directory(&path).context("open attachment directory")?;
        let directory = Self { path, file };
        directory.verify()?;
        Ok(directory)
    }

    fn verify(&self) -> Result<()> {
        let current = fs::symlink_metadata(&self.path)?;
        ensure!(
            current.is_dir() && identity(&current) == identity(&self.file.metadata()?),
            "attachment directory was replaced"
        );
        Ok(())
    }

    fn check_download_directory(&self) -> Result<()> {
        // A malformed marker still reserves the directory.
        ensure!(
            entry_stat(&self.file, MANAGED_ARTIFACT_MARKER)?.is_none()
                && !self.is_legacy_artifact_directory()?,
            "cannot Download into the managed attachment directory"
        );
        Ok(())
    }

    fn is_legacy_artifact_directory(&self) -> Result<bool> {
        // An unmarked store still has the original private directory and database layout.
        if !self
            .path
            .file_name()
            .is_some_and(|name| name.as_bytes().eq_ignore_ascii_case(b"channel-artifacts"))
            || !private_directory(&self.file.metadata()?)
        {
            return Ok(false);
        }
        let uid = unsafe { libc::geteuid() };
        if !entry_stat(&self.file, c"..")?.is_some_and(|parent| {
            parent.st_uid == uid
                && parent.st_mode & libc::S_IFMT == libc::S_IFDIR
                && parent.st_mode & 0o077 == 0
        }) {
            return Ok(false);
        }
        Ok(
            entry_stat(&self.file, c"../channels.sqlite3")?.is_some_and(|database| {
                database.st_uid == uid
                    && database.st_mode & libc::S_IFMT == libc::S_IFREG
                    && database.st_mode & 0o077 == 0
                    && database.st_nlink == 1
            }),
        )
    }
}

enum Publish {
    NoClobber,
    Overwrite,
    Cache,
}

struct Stored {
    path: PathBuf,
    file: File,
    stamp: SourceStamp,
}

fn store(
    directory: &Directory,
    name: &CStr,
    policy: Publish,
    length: u64,
    digest: [u8; 32],
    cancel: &TransferCancellation<'_>,
    receive: impl FnOnce(&mut File) -> Result<[u8; 32]>,
) -> Result<Stored> {
    check_cancel(cancel)?;
    directory.verify()?;
    let path = directory.path.join(OsStr::from_bytes(name.to_bytes()));
    let overwrite = matches!(policy, Publish::Overwrite);
    if !overwrite {
        check_no_clobber(&directory.file, name)?;
    }
    let mut generated = *b".bkpr-attachment-00000000000000000000000000000000\0";
    let stage_name = if matches!(policy, Publish::Cache) {
        CACHE_INCOMING
    } else {
        const PREFIX: usize = b".bkpr-attachment-".len();
        uuid::Uuid::new_v4()
            .simple()
            .encode_lower(&mut generated[PREFIX..PREFIX + 32]);
        CStr::from_bytes_with_nul(&generated).expect("ASCII temporary name")
    };
    let mut stage = Stage::create(&directory.file, stage_name)?;
    let file = stage.create_payload()?;
    let written_digest = receive(file)?;
    let metadata = file.metadata()?;
    ensure!(
        private_regular_file(&metadata),
        "unsafe attachment temporary file"
    );
    ensure!(
        metadata.len() == length && written_digest == digest,
        "attachment length or digest mismatch"
    );
    check_cancel(cancel)?;
    file.sync_all().context("sync verified attachment")?;
    directory.verify()?;
    let staged = open_at(
        &stage.file,
        PAYLOAD,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )?;
    let stamp = SourceStamp::from_metadata(&metadata)?;
    ensure!(
        SourceStamp::from_metadata(&staged.metadata()?)? == stamp,
        "attachment temporary file changed before publication"
    );
    if !matches!(policy, Publish::Cache) {
        // An existing directory may have become managed while bytes were in flight.
        directory.check_download_directory()?;
    }
    check_cancel(cancel)?;
    stage
        .publish(name, overwrite)
        .context("publish verified attachment")?;
    Ok(Stored {
        path,
        file: staged,
        stamp,
    })
}

fn check_no_clobber(directory: &File, name: &CStr) -> Result<()> {
    if entry_stat(directory, name)?.is_some() {
        return Err(io::Error::from(io::ErrorKind::AlreadyExists))
            .context("attachment destination already exists");
    }
    Ok(())
}

// The sibling staging directory keeps the named payload private even in a shared parent.
// Publishing and cleanup use directory descriptors, not a path that could be redirected.
struct Stage<'a> {
    parent: &'a File,
    name: &'a CStr,
    file: File,
    payload: Option<File>,
}

impl<'a> Stage<'a> {
    fn create(parent: &'a File, name: &'a CStr) -> Result<Self> {
        mkdir_at(parent, name).context("create private attachment staging")?;
        Self::open(parent, name).context("open private attachment staging")
    }

    fn open(parent: &'a File, name: &'a CStr) -> Result<Self> {
        let file = open_at(parent, name, DIRECTORY_FLAGS, 0)?;
        ensure!(
            private_directory(&file.metadata()?),
            "unsafe attachment staging directory"
        );
        Ok(Self {
            parent,
            name,
            file,
            payload: None,
        })
    }

    fn create_payload(&mut self) -> Result<&mut File> {
        let file = open_at(
            &self.file,
            PAYLOAD,
            libc::O_CREAT | libc::O_EXCL | libc::O_RDWR | libc::O_NOFOLLOW,
            0o600,
        )
        .context("create private attachment temporary file")?;
        Ok(self.payload.insert(file))
    }

    fn publish(&mut self, destination: &CStr, overwrite: bool) -> io::Result<()> {
        let from = self.file.as_raw_fd();
        let to = self.parent.as_raw_fd();
        if overwrite {
            if unsafe { libc::renameat(from, PAYLOAD.as_ptr(), to, destination.as_ptr()) } == -1 {
                return Err(io::Error::last_os_error());
            }
        } else {
            match rename_noreplace(from, to, destination) {
                Ok(()) => {}
                Err(error) if unsupported_rename(&error) => {
                    if unsafe { libc::linkat(from, PAYLOAD.as_ptr(), to, destination.as_ptr(), 0) }
                        == -1
                    {
                        return Err(io::Error::last_os_error());
                    }
                    return Ok(()); // Drop removes the staging link.
                }
                Err(error) => return Err(error),
            }
        }
        self.payload = None;
        Ok(())
    }
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if let Some(owned) = &self.payload
            && let Ok(entry) = open_at(
                &self.file,
                PAYLOAD,
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                0,
            )
            && let Ok(entry) = entry.metadata()
            && let Ok(owned) = owned.metadata()
            && identity(&entry) == identity(&owned)
        {
            let _ = unlink_at(&self.file, PAYLOAD, 0);
        }
        if let Ok(entry) = open_at(self.parent, self.name, DIRECTORY_FLAGS, 0)
            && let Ok(entry) = entry.metadata()
            && let Ok(staged) = self.file.metadata()
            && identity(&entry) == identity(&staged)
        {
            let _ = unlink_at(self.parent, self.name, libc::AT_REMOVEDIR);
        }
    }
}

fn unsupported_rename(error: &io::Error) -> bool {
    error.raw_os_error().is_some_and(|code| {
        [libc::ENOSYS, libc::ENOTSUP, libc::EOPNOTSUPP].contains(&code)
            // Linux can report EINVAL when a filesystem does not support this fixed flag.
            || (cfg!(target_os = "linux") && code == libc::EINVAL)
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_noreplace(from: libc::c_int, to: libc::c_int, destination: &CStr) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            from,
            PAYLOAD.as_ptr(),
            to,
            destination.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    let result = unsafe {
        libc::renameatx_np(
            from,
            PAYLOAD.as_ptr(),
            to,
            destination.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn rename_noreplace(_: libc::c_int, _: libc::c_int, _: &CStr) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(libc::ENOSYS))
}

fn entry_stat(dir: &File, name: &CStr) -> io::Result<Option<libc::stat>> {
    let mut entry = std::mem::MaybeUninit::uninit();
    if unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            entry.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
    {
        // SAFETY: successful fstatat initialized the result.
        return Ok(Some(unsafe { entry.assume_init() }));
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::NotFound {
        Ok(None)
    } else {
        Err(error)
    }
}

fn open_at(dir: &File, name: &CStr, flags: libc::c_int, mode: libc::mode_t) -> io::Result<File> {
    // The variadic openat mode argument is passed as a promoted C integer.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC,
            libc::c_uint::from(mode),
        )
    };
    if fd == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn mkdir_at(dir: &File, name: &CStr) -> io::Result<()> {
    if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn unlink_at(dir: &File, name: &CStr, flags: libc::c_int) -> io::Result<()> {
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[derive(Clone, Copy)]
struct CacheBudget {
    bytes: u64,
    entries: usize,
}

struct CacheEntry {
    name: CString,
    bytes: u64,
    prepared_at: SystemTime,
}

fn private_regular_file(metadata: &Metadata) -> bool {
    metadata.is_file()
        && metadata.uid() == unsafe { libc::geteuid() }
        && metadata.nlink() == 1
        && metadata.mode() & 0o7177 == 0
}

fn private_directory(metadata: &Metadata) -> bool {
    metadata.is_dir()
        && metadata.uid() == unsafe { libc::geteuid() }
        && metadata.mode() & 0o077 == 0
}

struct CacheLock<'a>(&'a File);

impl Drop for CacheLock<'_> {
    fn drop(&mut self) {
        // A fork can retain this open file description after our own fd closes.
        let _ = self.0.unlock();
    }
}

fn open_cache_root(root: &Path) -> Result<Directory> {
    ensure!(
        root.is_absolute() && root.file_name().is_some(),
        "attachment cache needs an absolute private directory"
    );
    let uid = unsafe { libc::geteuid() };
    let mut path = PathBuf::from("/");
    for component in root.components() {
        let name = match component {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(name) => name,
            _ => anyhow::bail!("attachment cache may not traverse parent components"),
        };
        path.push(name);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match DirBuilder::new().mode(0o700).create(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error.into()),
                }
                fs::symlink_metadata(&path)?
            }
            Err(error) => return Err(error.into()),
        };
        ensure!(
            metadata.is_dir()
                && (metadata.uid() == uid || metadata.uid() == 0)
                && (metadata.mode() & 0o022 == 0 || metadata.mode() & 0o1000 != 0),
            "unsafe directory in attachment cache path"
        );
    }
    let directory = Directory::open(path)?;
    let metadata = directory.file.metadata()?;
    ensure!(
        private_directory(&metadata),
        "attachment cache directory is not private"
    );
    Ok(directory)
}

fn open_cache_protection(directory: &Directory) -> Result<Directory> {
    match mkdir_at(&directory.file, CACHE_PROTECTION) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).context("create attachment cache protection"),
    }
    let protection = Directory {
        path: directory
            .path
            .join(OsStr::from_bytes(CACHE_PROTECTION.to_bytes())),
        file: open_at(&directory.file, CACHE_PROTECTION, DIRECTORY_FLAGS, 0)
            .context("open attachment cache protection")?,
    };
    ensure!(
        private_directory(&protection.file.metadata()?),
        "unsafe attachment cache protection directory"
    );
    protection.verify()?;
    Ok(protection)
}

fn check_cache_name(name: &OsStr) -> Result<()> {
    let name = name.to_str().context("unexpected attachment cache entry")?;
    let (digest, extension) = name
        .split_once('.')
        .map_or((name, None), |(hex, extension)| (hex, Some(extension)));
    ensure!(
        digest.len() == SHA256_HEX_LEN
            && digest
                .as_bytes()
                .iter()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
            && extension.is_none_or(|extension| {
                !extension.is_empty()
                    && !extension.contains(['.', '\\'])
                    && !extension.chars().any(char::is_control)
            }),
        "unexpected attachment cache entry"
    );
    Ok(())
}

fn check_protection_marker(metadata: &Metadata) -> Result<()> {
    ensure!(
        private_regular_file(metadata) && metadata.len() == 0,
        "unsafe attachment cache protection marker"
    );
    Ok(())
}

fn cache_entries(
    directory: &Directory,
    protection: &Directory,
    max_entries: usize,
) -> Result<Vec<CacheEntry>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(&directory.path)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.as_bytes() == CACHE_PROTECTION.to_bytes() {
            continue;
        }
        let metadata = entry.metadata()?;
        ensure!(
            private_regular_file(&metadata),
            "unsafe attachment cache entry"
        );
        check_cache_name(&name)?;
        ensure!(
            entries.len() < max_entries,
            "too many attachment cache entries"
        );
        entries.push(CacheEntry {
            name: CString::new(name.into_vec())?,
            bytes: metadata.len(),
            // Older caches recorded their most recent verified Open on the payload.
            prepared_at: metadata.modified()?,
        });
    }
    entries.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    let mut orphaned = Vec::new();
    for (index, marker) in fs::read_dir(&protection.path)?.enumerate() {
        ensure!(
            index < max_entries,
            "too many attachment cache protection markers"
        );
        let marker = marker?;
        let metadata = marker.metadata()?;
        check_protection_marker(&metadata)?;
        let name = marker.file_name();
        let key = name.as_bytes();
        if let Ok(index) = entries.binary_search_by(|entry| entry.name.to_bytes().cmp(key)) {
            entries[index].prepared_at = metadata.modified()?;
        } else {
            check_cache_name(&name)?;
            orphaned.push(CString::new(name.into_vec())?);
        }
    }
    for name in orphaned {
        unlink_at(&protection.file, &name, 0)
            .context("remove orphaned attachment cache protection")?;
    }
    Ok(entries)
}

fn protect_open(protection: &Directory, name: &CStr) -> Result<()> {
    protection.verify()?;
    let marker = open_at(
        &protection.file,
        name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CREAT,
        0o600,
    )
    .context("open attachment cache protection marker")?;
    check_protection_marker(&marker.metadata()?)?;
    // Touch only the marker: mtime and ctime on the payload are part of every held SourceStamp.
    marker
        .set_modified(SystemTime::now())
        .context("refresh attachment cache protection")
}

fn remove_cache_entry(
    directory: &Directory,
    protection: &Directory,
    name: &CStr,
) -> io::Result<()> {
    // Remove the marker first so a crash cannot leave protection attached to a future payload.
    match unlink_at(&protection.file, name, 0) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    unlink_at(&directory.file, name, 0)
}

fn make_room(
    directory: &Directory,
    protection: &Directory,
    entries: &mut [CacheEntry],
    budget: CacheBudget,
    length: u64,
) -> Result<()> {
    let mut count = entries.len();
    let mut bytes = entries.iter().try_fold(length, |total, entry| {
        total
            .checked_add(entry.bytes)
            .context("attachment cache size overflow")
    })?;
    if count < budget.entries && bytes <= budget.bytes {
        return Ok(());
    }
    entries.sort_unstable_by(|left, right| {
        left.prepared_at
            .cmp(&right.prepared_at)
            .then_with(|| left.name.cmp(&right.name))
    });
    let now = SystemTime::now();
    let mut evict = 0;
    for entry in &*entries {
        if now.duration_since(entry.prepared_at).unwrap_or_default() < OPEN_PROTECTION {
            break;
        }
        count -= 1;
        bytes -= entry.bytes;
        evict += 1;
        if count < budget.entries && bytes <= budget.bytes {
            break;
        }
    }
    ensure!(
        count < budget.entries && bytes <= budget.bytes,
        "attachment cache is full of recently opened files; use Download"
    );
    for entry in &entries[..evict] {
        remove_cache_entry(directory, protection, &entry.name)
            .context("evict attachment cache entry")?;
    }
    Ok(())
}

fn open_extension(path: &Path) -> Option<&str> {
    path.extension()
        .and_then(OsStr::to_str)
        .filter(|ext| !ext.is_empty())
}

fn cache_verified_with_budget(
    root: &Path,
    budget: CacheBudget,
    display_name: &str,
    length: u64,
    digest: [u8; 32],
    cancel: &TransferCancellation<'_>,
    receive: impl FnOnce(&mut File) -> Result<[u8; 32]>,
) -> Result<Source> {
    check_length(length)?;
    check_cancel(cancel)?;
    ensure!(
        budget.entries > 0 && length <= budget.bytes,
        "attachment exceeds cache capacity"
    );
    let directory = open_cache_root(root)?;
    match directory.file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => anyhow::bail!("attachment cache is busy"),
        Err(TryLockError::Error(error)) => return Err(error).context("lock attachment cache"),
    }
    let _lock = CacheLock(&directory.file);
    directory.verify()?;
    remove_abandoned_stage(&directory)?;
    let protection = open_cache_protection(&directory)?;
    let mut entries = cache_entries(&directory, &protection, budget.entries)?;
    let mut leaf = [0; CACHE_NAME_BYTES + 1];
    for (byte, digits) in digest
        .iter()
        .zip(leaf[..SHA256_HEX_LEN].chunks_exact_mut(2))
    {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        digits[0] = HEX[usize::from(byte >> 4)];
        digits[1] = HEX[usize::from(byte & 0xf)];
    }
    let mut end = SHA256_HEX_LEN;
    if let Some(extension) = open_extension(Path::new(display_name))
        && extension.len() < CACHE_NAME_BYTES - end
    {
        leaf[end] = b'.';
        end += 1;
        let suffix = &mut leaf[end..end + extension.len()];
        suffix.copy_from_slice(extension.as_bytes());
        suffix.make_ascii_lowercase();
        end += suffix.len();
    }
    let name = CStr::from_bytes_with_nul(&leaf[..=end]).expect("ASCII cache filename");
    let path = directory.path.join(OsStr::from_bytes(name.to_bytes()));
    let existing = entries.binary_search_by(|entry| entry.name.as_c_str().cmp(name));
    let replace_corrupt = if let Ok(index) = existing {
        let entry = entries.swap_remove(index);
        if entry.bytes == length {
            let mut source = Source::open(&path)?;
            ensure!(
                private_regular_file(&source.file.metadata()?),
                "unsafe attachment cache entry"
            );
            if source.copy_to(&mut io::sink(), cancel)? == digest {
                directory.verify()?;
                make_room(&directory, &protection, &mut entries, budget, length)?;
                check_cancel(cancel)?;
                protect_open(&protection, name)?;
                return Ok(source);
            }
        }
        true
    } else {
        false
    };
    make_room(&directory, &protection, &mut entries, budget, length)?;
    if replace_corrupt {
        remove_cache_entry(&directory, &protection, name)
            .context("discard corrupted attachment cache entry")?;
    }
    let stored = store(
        &directory,
        name,
        Publish::Cache,
        length,
        digest,
        cancel,
        receive,
    )?;
    // Publishing and removing the staging link changes ctime. Keep the read
    // descriptor from the verified stage, then check the new pathname against it.
    let metadata = stored.file.metadata()?;
    let stamp = SourceStamp::from_metadata(&metadata)?;
    ensure!(
        private_regular_file(&metadata)
            && stamp.identity == stored.stamp.identity
            && stamp.modified == stored.stamp.modified
            && stamp.mode == stored.stamp.mode
            && stamp.length == stored.stamp.length,
        "attachment cache entry changed during publication"
    );
    let source = Source {
        file: stored.file,
        path: Some(stored.path),
        stamp,
    };
    source.verify()?;
    check_cancel(cancel)?;
    protect_open(&protection, name)?;
    Ok(source)
}

fn remove_abandoned_stage(directory: &Directory) -> Result<()> {
    // The lease is held, so a previous writer with this staging entry must have exited.
    let mut stage = match Stage::open(&directory.file, CACHE_INCOMING) {
        Ok(stage) => stage,
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
        {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    // There can be two links if the last process exited just after publishing.
    match open_at(
        &stage.file,
        PAYLOAD,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    ) {
        Ok(file) => {
            ensure!(
                file.metadata()?.is_file(),
                "unsafe abandoned attachment file"
            );
            stage.payload = Some(file);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    drop(stage);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::{Duration, UNIX_EPOCH};
    use tokio_util::sync::CancellationToken;

    fn scratch() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let path = fs::canonicalize(temp.path()).unwrap();
        (temp, path)
    }

    fn digest(bytes: &[u8]) -> [u8; 32] {
        Sha256::digest(bytes).into()
    }

    fn write_bytes(file: &mut File, bytes: &[u8]) -> Result<[u8; 32]> {
        file.write_all(bytes)?;
        Ok(digest(bytes))
    }

    fn mark_managed(directory: &Path) -> io::Result<()> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o400)
            .open(directory.join(OsStr::from_bytes(MANAGED_ARTIFACT_MARKER.to_bytes())))?;
        Ok(())
    }

    #[test]
    fn selected_file_cannot_be_replaced_with_equal_bytes() {
        let (_temp, root) = scratch();
        let path = root.join("source");
        fs::write(&path, b"same").unwrap();
        let stamp = SourceStamp::select(&path).unwrap();
        let source = Source::open_selected(&path, &stamp).unwrap();
        fs::rename(&path, root.join("original")).unwrap();
        fs::write(&path, b"same").unwrap();
        assert!(source.verify().is_err());
        assert!(Source::open_selected(&path, &stamp).is_err());
    }

    #[test]
    fn nanosecond_timestamp_changes_invalidate_a_selection() {
        let (_temp, root) = scratch();
        let path = root.join("source");
        let file = File::create(&path).unwrap();
        let second = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        file.set_modified(second + Duration::from_nanos(1)).unwrap();
        let source = Source::open(&path).unwrap();
        file.set_modified(second + Duration::from_nanos(2)).unwrap();
        assert!(source.verify().is_err());
    }

    #[test]
    fn source_rejects_nonregular_paths_and_enforces_inclusive_limit() {
        let (_temp, root) = scratch();
        let path = root.join("source");
        let link = root.join("link");
        let file = File::create(&path).unwrap();
        file.set_len(MAX_LENGTH).unwrap();
        assert_eq!(Source::open(&path).unwrap().len(), MAX_LENGTH);
        symlink(&path, &link).unwrap();
        assert!(SourceStamp::select(&link).is_err());
        assert!(Source::open(&root).is_err());
        let fifo = CString::new(root.join("fifo").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(Source::open(&root.join("fifo")).is_err());
        file.set_len(MAX_LENGTH + 1).unwrap();
        assert!(Source::open(&path).is_err());
    }

    #[test]
    fn a_private_spool_has_no_path_and_copies_from_the_start() {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"clipboard").unwrap();
        let mut source = Source::from_file(file).unwrap();
        let mut output = Vec::new();
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        let copied = source.copy_to(&mut output, &cancel).unwrap();
        assert_eq!(output, b"clipboard");
        assert_eq!(copied, digest(b"clipboard"));
        source.file.set_len(0).unwrap();
        assert!(source.verify().is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn copying_rejects_bytes_beyond_the_reported_size() {
        // procfs reports zero length for this regular file even though a read returns bytes.
        let path = Path::new("/proc/self/status");
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        let mut source = Source::open(path).unwrap();
        assert!(source.is_empty());
        assert_eq!(
            source
                .copy_to(&mut io::sink(), &cancel)
                .unwrap_err()
                .to_string(),
            "attachment source contains more bytes than declared"
        );
    }

    #[test]
    fn failed_payload_creation_does_not_unlink_the_existing_entry() {
        let (_temp, root) = scratch();
        let parent = File::open(&root).unwrap();
        let mut stage = Stage::create(&parent, c"stage").unwrap();
        let payload = root.join("stage/payload");
        fs::write(&payload, b"not ours").unwrap();
        let error = stage.create_payload().unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::AlreadyExists
        );
        drop(stage);
        assert_eq!(fs::read(payload).unwrap(), b"not ours");
    }

    #[test]
    fn download_requires_a_regular_filename_and_preserves_unix_bytes() {
        let (_temp, root) = scratch();
        let name = OsStr::from_bytes(b"download-\xff");
        let path = root.join(name);
        fs::write(&path, b"unchanged").unwrap();
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        for suffix in ["/", "/.", "/./"] {
            let mut invalid = path.as_os_str().to_owned();
            invalid.push(suffix);
            assert!(
                download(
                    Path::new(&invalid),
                    None,
                    true,
                    4,
                    digest(b"test"),
                    &cancel,
                    |_| panic!("directory-only destinations must not invoke the receiver"),
                )
                .is_err()
            );
        }
        assert_eq!(fs::read(&path).unwrap(), b"unchanged");
        let aliased = root.join(".").join(name);
        let downloaded = download(
            &aliased,
            None,
            true,
            4,
            digest(b"test"),
            &cancel,
            |output| write_bytes(output, b"test"),
        )
        .unwrap();
        assert_eq!(downloaded.file_name(), Some(name));
        assert_eq!(fs::read(path).unwrap(), b"test");
    }

    #[test]
    fn download_protects_managed_artifact_directory_through_parent_aliases() {
        let (_temp, root) = scratch();
        let managed = root.join("channel-artifacts");
        let alias = root.join("alias");
        fs::create_dir(&managed).unwrap();
        symlink(&managed, &alias).unwrap();
        let original = managed.join("existing");
        fs::write(&original, b"original").unwrap();
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        let protected = protected_directory(&managed).unwrap();
        let reject = |path: &Path, overwrite| {
            let error = download(
                path,
                Some(&protected),
                overwrite,
                4,
                digest(b"test"),
                &cancel,
                |_| panic!("managed destinations must not invoke the receiver"),
            )
            .unwrap_err();
            assert!(error.to_string().contains("managed attachment directory"));
        };
        reject(&managed.join("new"), false);
        reject(&alias.join("existing"), true);
        assert_eq!(fs::read_dir(&managed).unwrap().count(), 1);
        let moved = root.join("moved");
        fs::rename(&managed, &moved).unwrap();
        fs::create_dir(&managed).unwrap();
        let original = moved.join("existing");
        reject(&original, true);
        assert_eq!(fs::read(original).unwrap(), b"original");
        let outside = root.join("new");
        download(
            &outside,
            Some(&protected),
            false,
            4,
            digest(b"test"),
            &cancel,
            |output| write_bytes(output, b"test"),
        )
        .unwrap();
        assert_eq!(fs::read(outside).unwrap(), b"test");
    }

    #[test]
    fn remote_and_other_session_downloads_refuse_marked_destinations() {
        let (_temp, root) = scratch();
        let source = protected_directory(&root).unwrap();
        let managed = root.join("channel-artifacts");
        DirBuilder::new().mode(0o700).create(&managed).unwrap();
        mark_managed(&managed).unwrap();
        fs::write(managed.join("existing"), b"original").unwrap();
        let moved = root.join("moved");
        fs::rename(&managed, &moved).unwrap();
        let alias = root.join("alias");
        symlink(&moved, &alias).unwrap();
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        for protected in [None, Some(&source)] {
            for (name, overwrite) in [("new", false), ("existing", true)] {
                let error = download(
                    &alias.join(name),
                    protected,
                    overwrite,
                    4,
                    digest(b"test"),
                    &cancel,
                    |_| panic!("managed destinations must not invoke the receiver"),
                )
                .unwrap_err();
                assert!(error.to_string().contains("managed attachment directory"));
            }
        }
        assert!(check_download_available(&alias.join("new")).is_err());
        assert_eq!(fs::read(moved.join("existing")).unwrap(), b"original");
        assert!(!moved.join("new").exists());
        assert_eq!(fs::read_dir(moved).unwrap().count(), 2);
    }

    #[test]
    fn pre_marker_directory_requires_the_private_legacy_store_layout() {
        let (_temp, root) = scratch();
        let session = root.join("session");
        let directory = session.join("channel-artifacts");
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&directory)
            .unwrap();
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        let dest = directory.join("file");
        check_download_available(&dest).unwrap();
        download(&dest, None, false, 4, digest(b"test"), &cancel, |output| {
            write_bytes(output, b"test")
        })
        .unwrap();

        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(session.join("channels.sqlite3"))
            .unwrap();
        assert!(check_download_available(&directory.join("unused")).is_err());
        let error = download(&dest, None, true, 4, digest(b"next"), &cancel, |_| {
            panic!("legacy managed destinations must not invoke the receiver")
        })
        .unwrap_err();
        assert!(error.to_string().contains("managed attachment directory"));
        assert_eq!(fs::read(dest).unwrap(), b"test");
    }

    #[test]
    fn directory_marked_during_receipt_is_not_published_into() {
        let (_temp, root) = scratch();
        let dest = root.join("new");
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        let error = download(&dest, None, true, 4, digest(b"test"), &cancel, |output| {
            mark_managed(&root)?;
            write_bytes(output, b"test")
        })
        .unwrap_err();
        assert!(error.to_string().contains("managed attachment directory"));
        assert!(!dest.exists());
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);
    }

    #[test]
    fn no_overwrite_preflight_recognizes_dangling_links_and_allows_exclusive_publish() {
        let (_temp, root) = scratch();
        let path = root.join("download");
        let absent = root.join("absent");
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        symlink(&absent, &path).unwrap();
        let error = check_download_available(&path).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read_link(&path).unwrap(), absent);
        fs::remove_file(&path).unwrap();
        check_download_available(&path).unwrap();
        let published = download(&path, None, false, 4, digest(b"test"), &cancel, |output| {
            write_bytes(output, b"test")
        })
        .unwrap();
        assert_eq!(published, path);
        assert_eq!(fs::read(&path).unwrap(), b"test");
        assert_eq!(fs::metadata(&path).unwrap().nlink(), 1);
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);
    }

    #[test]
    fn destination_created_during_download_is_not_clobbered() {
        let (_temp, root) = scratch();
        let path = root.join("download");
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        let result = download(&path, None, false, 4, digest(b"test"), &cancel, |output| {
            fs::write(&path, b"other")?;
            write_bytes(output, b"test")
        });
        let kind = |error: anyhow::Error| error.downcast_ref::<io::Error>().map(io::Error::kind);
        assert_eq!(
            kind(result.unwrap_err()),
            Some(io::ErrorKind::AlreadyExists)
        );
        assert_eq!(fs::read(&path).unwrap(), b"other");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        assert_eq!(
            kind(check_download_available(&path).unwrap_err()),
            Some(io::ErrorKind::AlreadyExists)
        );
        let existing = download(&path, None, false, 4, digest(b"test"), &cancel, |_| {
            panic!("an existing destination must not invoke the receiver")
        });
        assert_eq!(
            kind(existing.unwrap_err()),
            Some(io::ErrorKind::AlreadyExists)
        );

        download(&path, None, true, 4, digest(b"test"), &cancel, |output| {
            write_bytes(output, b"test")
        })
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"test");
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o177, 0);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    }

    #[test]
    fn replacing_download_directory_cannot_redirect_publication_or_cleanup() {
        let (_temp, root) = scratch();
        let original = root.join("original");
        let displaced = root.join("displaced");
        fs::create_dir(&original).unwrap();
        let path = original.join("download");
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        let result = download(&path, None, true, 4, digest(b"test"), &cancel, |output| {
            fs::rename(&original, &displaced)?;
            fs::create_dir(&original)?;
            fs::write(&path, b"replacement")?;
            write_bytes(output, b"test")
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"replacement");
        assert_eq!(fs::read_dir(displaced).unwrap().count(), 0);
    }

    #[test]
    fn cancellation_or_invalid_download_never_publishes() {
        let (_temp, root) = scratch();
        let path = root.join("download");
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        assert!(
            download(&path, None, false, 4, digest(b"test"), &cancel, |output| {
                write_bytes(output, b"oops")
            })
            .is_err()
        );
        assert!(
            download(&path, None, false, 4, digest(b"test"), &cancel, |output| {
                output.write_all(b"too long")?;
                Ok(digest(b"test"))
            })
            .is_err()
        );
        assert!(
            download(&path, None, false, 4, digest(b"test"), &cancel, |output| {
                token.cancel();
                write_bytes(output, b"test")
            })
            .is_err()
        );
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    }

    fn cached_open(
        root: &Path,
        name: &str,
        length: u64,
        digest: [u8; 32],
        cancel: &TransferCancellation<'_>,
        receive: impl FnOnce(&mut File) -> Result<[u8; 32]>,
    ) -> Result<PathBuf> {
        cache_verified(root, name, length, digest, cancel, receive)?
            .verified_path()
            .map(Path::to_path_buf)
    }

    fn protection_marker(path: &Path) -> PathBuf {
        path.parent()
            .unwrap()
            .join(OsStr::from_bytes(CACHE_PROTECTION.to_bytes()))
            .join(path.file_name().unwrap())
    }

    fn expire_protection(path: &Path) {
        File::open(protection_marker(path))
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
    }

    #[test]
    fn cache_revalidates_hits_and_repairs_corrupted_contents() {
        let (_temp, root) = scratch();
        let cache = root.join("cache");
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        let expected = digest(b"test");
        let entry = cached_open(&cache, "report.TXT", 4, expected, &cancel, |output| {
            write_bytes(output, b"test")
        })
        .unwrap();
        assert_eq!(entry.parent(), Some(cache.as_path()));
        assert_eq!(entry.extension(), Some(OsStr::new("txt")));
        assert_eq!(fs::metadata(&entry).unwrap().mode() & 0o177, 0);
        let reused = cached_open(&cache, "renamed.txt", 4, expected, &cancel, |_| {
            panic!("a verified cache hit must not invoke the receiver")
        })
        .unwrap();
        assert_eq!(reused, entry);
        fs::write(&entry, b"oops").unwrap();
        cached_open(&cache, "report.txt", 4, expected, &cancel, |output| {
            write_bytes(output, b"test")
        })
        .unwrap();
        assert_eq!(fs::read(&entry).unwrap(), b"test");
    }

    #[test]
    fn another_verified_open_keeps_the_first_target_valid_until_the_path_changes() {
        let (_temp, root) = scratch();
        let cache = root.join("cache");
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        let expected = digest(b"same");
        let mut first = cache_verified(&cache, "report.TXT", 4, expected, &cancel, |output| {
            let digest = write_bytes(output, b"same")?;
            output.set_modified(UNIX_EPOCH)?;
            Ok(digest)
        })
        .unwrap();
        let path = first.verified_path().unwrap().to_owned();
        let mut second = cache_verified(&cache, "renamed.txt", 4, expected, &cancel, |_| {
            panic!("a verified cache hit must not invoke the receiver")
        })
        .unwrap();
        for source in [&mut first, &mut second] {
            assert_eq!(source.verified_path().unwrap(), path.as_path());
            assert_eq!(source.copy_to(&mut io::sink(), &cancel).unwrap(), expected);
        }

        let replacement = root.join("same-bytes.txt");
        fs::write(&replacement, b"same").unwrap();
        fs::set_permissions(&replacement, fs::Permissions::from_mode(0o600)).unwrap();
        fs::rename(replacement, path).unwrap();
        assert!(first.verified_path().is_err());
        assert!(second.verified_path().is_err());
    }

    #[test]
    fn cache_preserves_handler_suffixes_and_keeps_extensionless_paths_bare() {
        let (_temp, root) = scratch();
        let cache = root.join("cache");
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        let expected = digest(b"test");
        let open = |name| {
            cached_open(&cache, name, 4, expected, &cancel, |output| {
                write_bytes(output, b"test")
            })
            .unwrap()
        };
        let photo = open("photo.JPEG");
        assert_eq!(photo.extension(), Some(OsStr::new("jpeg")));
        assert_eq!(photo.file_stem().unwrap().len(), SHA256_HEX_LEN);
        let bare = open("no-extension");
        assert!(bare.extension().is_none());
        assert_eq!(bare.file_name(), photo.file_stem());
        for (name, suffix) in [
            ("script.COMMAND", "command"),
            ("page.HTML", "html"),
            ("drawing.SVG", "svg"),
            ("launch.desktop", "desktop"),
            ("data.custom-type", "custom-type"),
            ("data.形式", "形式"),
        ] {
            let path = open(name);
            assert_eq!(path.extension(), Some(OsStr::new(suffix)));
            assert_eq!(fs::read(path).unwrap(), b"test");
        }
    }

    #[test]
    fn cache_protects_delayed_reads_and_refreshes_the_grace_on_a_hit() {
        let (_temp, root) = scratch();
        let cache = root.join("cache");
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        let budget = CacheBudget {
            bytes: 1,
            entries: 1,
        };
        let expected = digest(b"a");
        let open = |name, receive: fn(&mut File) -> Result<[u8; 32]>| {
            cache_verified_with_budget(&cache, budget, name, 1, expected, &cancel, receive)
                .and_then(|source| source.verified_path().map(Path::to_path_buf))
        };
        let write = |output: &mut File| {
            let digest = write_bytes(output, b"a")?;
            output.set_modified(UNIX_EPOCH)?;
            Ok(digest)
        };
        let abandon = |_: &mut File| -> Result<[u8; 32]> {
            panic!("a hit or protected full cache must not receive bytes")
        };
        let refuses_other = || {
            assert!(
                open("other.jpg", abandon)
                    .unwrap_err()
                    .to_string()
                    .contains("use Download")
            );
        };
        let first = open("image.PNG", write).unwrap();
        // The desktop handler may wait before reopening the verified pathname.
        refuses_other();
        assert_eq!(fs::read(&first).unwrap(), b"a");

        expire_protection(&first);
        let refreshed = open("renamed.png", abandon).unwrap();
        assert_eq!(refreshed, first);
        refuses_other();
        assert_eq!(fs::read(&refreshed).unwrap(), b"a");

        expire_protection(&refreshed);
        let replacement = open("other.jpg", write).unwrap();
        assert!(!refreshed.exists());
        assert_eq!(replacement.extension(), Some(OsStr::new("jpg")));
        assert_eq!(fs::read(replacement).unwrap(), b"a");
    }

    #[test]
    fn cache_rejects_symlinks_and_nonprivate_directories() {
        let (_temp, root) = scratch();
        let unsafe_root = root.join("unsafe");
        fs::create_dir(&unsafe_root).unwrap();
        fs::set_permissions(&unsafe_root, fs::Permissions::from_mode(0o777)).unwrap();
        let link = root.join("link");
        symlink(&unsafe_root, &link).unwrap();
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        for path in [&unsafe_root, &link.join("cache")] {
            assert!(
                cached_open(path, "a.txt", 1, digest(b"a"), &cancel, |_| {
                    panic!("unsafe caches must not invoke the receiver")
                })
                .is_err()
            );
        }
        let cache = root.join("cache");
        let entry = cached_open(&cache, "a.txt", 1, digest(b"a"), &cancel, |output| {
            write_bytes(output, b"a")
        })
        .unwrap();
        let external = root.join("external");
        fs::write(&external, b"a").unwrap();
        fs::remove_file(&entry).unwrap();
        symlink(&external, &entry).unwrap();
        assert!(
            cached_open(&cache, "a.txt", 1, digest(b"a"), &cancel, |_| {
                panic!("cache symlinks must not invoke the receiver")
            })
            .is_err()
        );
        assert_eq!(fs::read(external).unwrap(), b"a");
    }

    #[test]
    fn cache_bounds_bytes_and_entry_count() {
        let (_temp, root) = scratch();
        let cache = root.join("cache");
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        let budget = CacheBudget {
            bytes: 3,
            entries: 2,
        };
        let add = |bytes: &[u8]| {
            cache_verified_with_budget(
                &cache,
                budget,
                "content",
                bytes.len() as u64,
                digest(bytes),
                &cancel,
                |output| write_bytes(output, bytes),
            )
            .and_then(|source| source.verified_path().map(Path::to_path_buf))
        };
        let first = add(b"aa").unwrap();
        assert!(add(b"bb").unwrap_err().to_string().contains("use Download"));
        assert_eq!(fs::read(&first).unwrap(), b"aa");
        expire_protection(&first);
        let second = add(b"bb").unwrap();
        assert!(!first.exists());
        add(b"").unwrap();
        assert!(add(b"x").is_err());
        expire_protection(&second);
        add(b"x").unwrap();
        let cache_entries: Vec<_> = fs::read_dir(&cache)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_type().unwrap().is_file())
            .collect();
        assert_eq!(cache_entries.len(), budget.entries);
        assert!(
            cache_entries
                .into_iter()
                .map(|entry| entry.metadata().unwrap().len())
                .sum::<u64>()
                <= budget.bytes
        );
        let marker = protection_marker(&second);
        assert_eq!(
            fs::read_dir(marker.parent().unwrap()).unwrap().count(),
            budget.entries
        );
    }

    #[test]
    fn infeasible_cache_miss_preserves_both_eligible_and_protected_entries() {
        let (_temp, root) = scratch();
        let cache = root.join("cache");
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        let budget = CacheBudget {
            bytes: 4,
            entries: 3,
        };
        let open = |bytes: &[u8], receive: fn(&mut File, &[u8]) -> Result<[u8; 32]>| {
            cache_verified_with_budget(
                &cache,
                budget,
                "content",
                bytes.len() as u64,
                digest(bytes),
                &cancel,
                |output| receive(output, bytes),
            )
            .and_then(|source| source.verified_path().map(Path::to_path_buf))
        };
        let eligible = open(b"aa", write_bytes).unwrap();
        let protected = open(b"bb", write_bytes).unwrap();
        expire_protection(&eligible);
        let error = open(b"ccc", |_, _| panic!("the receiver must not start")).unwrap_err();
        assert!(error.to_string().contains("use Download"));
        assert_eq!(fs::read(&eligible).unwrap(), b"aa");
        assert_eq!(fs::read(&protected).unwrap(), b"bb");

        expire_protection(&protected);
        let replacement = open(b"ccc", write_bytes).unwrap();
        assert!(!eligible.exists());
        assert!(!protected.exists());
        assert_eq!(fs::read(replacement).unwrap(), b"ccc");
    }

    #[test]
    fn cache_is_busy_during_receipt_and_recovers_a_published_abandoned_stage() {
        let (_temp, root) = scratch();
        let cache = root.join("cache");
        let incoming = cache.join(".incoming");
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&incoming)
            .unwrap();
        let payload = incoming.join("payload");
        fs::write(&payload, b"a").unwrap();
        fs::set_permissions(&payload, fs::Permissions::from_mode(0o600)).unwrap();
        let published = cache.join(format!("{:x}.txt", Sha256::digest(b"a")));
        fs::hard_link(&payload, &published).unwrap();
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        let other = cache_verified_with_budget(
            &cache,
            CacheBudget {
                bytes: 1,
                entries: 1,
            },
            "other.txt",
            1,
            digest(b"b"),
            &cancel,
            |_| panic!("a recently opened legacy entry must still be protected"),
        );
        assert!(other.unwrap_err().to_string().contains("use Download"));
        let recovered = cached_open(&cache, "a.txt", 1, digest(b"a"), &cancel, |_| {
            panic!("a previously published payload must be reusable")
        })
        .unwrap();
        assert_eq!(recovered, published);
        assert!(!incoming.exists());
        fs::remove_file(&recovered).unwrap();
        cached_open(&cache, "b.txt", 1, digest(b"b"), &cancel, |output| {
            let busy = cached_open(&cache, "c.txt", 1, digest(b"c"), &cancel, |_| {
                panic!("the second receiver must not start")
            });
            assert_eq!(busy.unwrap_err().to_string(), "attachment cache is busy");
            write_bytes(output, b"b")
        })
        .unwrap();
        assert!(!incoming.exists());
        assert!(!protection_marker(&recovered).exists());
    }
}
