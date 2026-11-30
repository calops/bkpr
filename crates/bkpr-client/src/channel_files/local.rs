use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
#[cfg(any(target_os = "macos", test))]
use std::os::unix::fs::PermissionsExt;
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
const PAYLOAD: &CStr = c"payload";
const DIRECTORY_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
const SHA256_HEX_LEN: usize = 64;
// Handler hints are separate from the caller's content checks before launching a viewer.
const CACHE_EXTENSIONS: &[&str] = &[
    "bmp", "flac", "gif", "jpeg", "jpg", "log", "markdown", "md", "mov", "mp3", "mp4", "pdf",
    "png", "tif", "tiff", "txt", "wav", "webm", "webp",
];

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

    /// Reports whether the admitted source had any execute bit set.
    pub(super) fn executable(&self) -> bool {
        self.stamp.mode & 0o111 != 0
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

    /// Copies the exact checked source into a new private spool, preserving its executable flag.
    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn snapshot_to(
        &mut self,
        output: &mut File,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        let cancel = TransferCancellation::new(cancel);
        self.checked_copy(&cancel, |file, len| {
            copy_bytes(file, len, &mut *output, &cancel, |_| {})
        })?;
        if self.executable() {
            output.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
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

/// Opens and verifies an already authorized same-host original before it can be opened locally.
pub(super) fn verified_source(
    path: &Path,
    length: u64,
    digest: [u8; 32],
    cancel: &TransferCancellation<'_>,
) -> Result<Source> {
    check_cancel(cancel)?;
    check_length(length)?;
    let mut source = Source::open(path)?;
    ensure!(
        source.len() == length
            && copy_and_hash(&mut source.file, length, io::sink(), cancel)? == digest,
        "attachment length or digest mismatch"
    );
    source.file.rewind()?;
    source.verify()?;
    check_cancel(cancel)?;
    Ok(source)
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
    store(&directory, &name, policy, length, digest, cancel, receive)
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

pub(super) enum CacheContent<'a> {
    Attachment(&'a str),
    SourceText,
}

/// Return a verified, non-executable cache copy for a currently authorized Open.
/// A source-text entry is validated before publication or reuse and always ends in `.txt`.
/// On a miss `receive` returns the digest of the bytes it wrote.
pub(super) fn cache_verified(
    cache_root: &Path,
    content: CacheContent<'_>,
    length: u64,
    digest: [u8; 32],
    cancel: &TransferCancellation<'_>,
    receive: impl FnOnce(&mut File) -> Result<[u8; 32]>,
) -> Result<PathBuf> {
    cache_verified_with_budget(
        cache_root,
        CACHE_BUDGET,
        content,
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

fn store(
    directory: &Directory,
    name: &CStr,
    policy: Publish,
    length: u64,
    digest: [u8; 32],
    cancel: &TransferCancellation<'_>,
    receive: impl FnOnce(&mut File) -> Result<[u8; 32]>,
) -> Result<PathBuf> {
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
    ensure!(
        SourceStamp::from_metadata(&staged.metadata()?)? == SourceStamp::from_metadata(&metadata)?,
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
    Ok(path)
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
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } == -1 {
            return Err(io::Error::last_os_error()).context("create private attachment staging");
        }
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
    path: PathBuf,
    bytes: u64,
    modified: SystemTime,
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

fn cache_entries(directory: &Directory, max_entries: usize) -> Result<Vec<CacheEntry>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(&directory.path)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            private_regular_file(&metadata),
            "unsafe attachment cache entry"
        );
        let name = entry.file_name();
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
                && extension.is_none_or(|extension| CACHE_EXTENSIONS.contains(&extension)),
            "unexpected attachment cache entry"
        );
        ensure!(
            entries.len() < max_entries,
            "too many attachment cache entries"
        );
        entries.push(CacheEntry {
            path,
            bytes: metadata.len(),
            modified: metadata.modified()?,
        });
    }
    Ok(entries)
}

fn make_room(entries: &mut [CacheEntry], budget: CacheBudget, length: u64) -> Result<()> {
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
        left.modified
            .cmp(&right.modified)
            .then_with(|| left.path.cmp(&right.path))
    });
    let now = SystemTime::now();
    let mut evict = 0;
    for entry in &*entries {
        if now.duration_since(entry.modified).unwrap_or_default() < OPEN_PROTECTION {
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
        fs::remove_file(&entry.path).context("evict attachment cache entry")?;
    }
    Ok(())
}

fn validate_source_text(
    file: &mut File,
    mut remaining: u64,
    cancel: &TransferCancellation<'_>,
) -> Result<()> {
    const UNSAFE: &str = "This attachment is not safe source text; use Download instead";
    ensure!(remaining <= super::MAX_SOURCE_TEXT_BYTES, "{UNSAFE}");
    file.rewind()?;
    let mut buffer = [0; 8192];
    let mut tail = 0;
    let mut leading = true;
    let mut comment = false;
    let mut prefix = [0; 32];
    let mut used = 0;
    let safe_prefix = |prefix: &[u8]| {
        !prefix.starts_with(b"<")
            && !prefix.starts_with(b"MZ")
            && !prefix.starts_with(b"%!")
            && [
                b"{\\rtf".as_slice(),
                b"[Desktop Entry]",
                b"[KDE Desktop Entry]",
                b"[InternetShortcut]",
            ]
            .into_iter()
            .all(|kind| {
                !prefix
                    .get(..kind.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(kind))
            })
    };
    while remaining > 0 {
        check_cancel(cancel)?;
        let count = remaining.min((buffer.len() - tail) as u64) as usize;
        file.read_exact(&mut buffer[tail..tail + count])
            .context(UNSAFE)?;
        remaining -= count as u64;
        let input = &buffer[..tail + count];
        let text = match std::str::from_utf8(input) {
            Ok(text) => text,
            Err(error) if error.error_len().is_none() && remaining > 0 => {
                std::str::from_utf8(&input[..error.valid_up_to()]).context(UNSAFE)?
            }
            Err(error) => return Err(error).context(UNSAFE),
        };
        for ch in text.chars() {
            ensure!(
                !ch.is_control() || matches!(ch, '\r' | '\n' | '\t'),
                "{UNSAFE}"
            );
            if !leading {
                continue;
            }
            if matches!(ch, '\r' | '\n') {
                if used != 0 {
                    ensure!(safe_prefix(&prefix[..used]), "{UNSAFE}");
                    leading = false;
                }
                comment = false;
            } else if !comment {
                if used == 0 && (ch.is_whitespace() || ch == '\u{feff}') {
                    continue;
                }
                if used == 0 && matches!(ch, '#' | ';') {
                    comment = true;
                    continue;
                }
                prefix[used] = if ch.is_ascii() { ch as u8 } else { 0x80 };
                used += 1;
                if used == prefix.len() {
                    ensure!(safe_prefix(&prefix), "{UNSAFE}");
                    leading = false;
                }
            }
        }
        let valid = text.len();
        let total = input.len();
        tail = total - valid;
        buffer.copy_within(valid..total, 0);
    }
    ensure!(!leading || safe_prefix(&prefix[..used]), "{UNSAFE}");
    Ok(())
}

fn cache_verified_with_budget(
    root: &Path,
    budget: CacheBudget,
    content: CacheContent<'_>,
    length: u64,
    digest: [u8; 32],
    cancel: &TransferCancellation<'_>,
    receive: impl FnOnce(&mut File) -> Result<[u8; 32]>,
) -> Result<PathBuf> {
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
    directory.verify()?;
    remove_abandoned_stage(&directory)?;
    let mut entries = cache_entries(&directory, budget.entries)?;
    let mut leaf = [0; SHA256_HEX_LEN + 1 + 16 + 1];
    for (byte, digits) in digest
        .iter()
        .zip(leaf[..SHA256_HEX_LEN].chunks_exact_mut(2))
    {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        digits[0] = HEX[usize::from(byte >> 4)];
        digits[1] = HEX[usize::from(byte & 0xf)];
    }
    let mut end = SHA256_HEX_LEN;
    let display_name = match content {
        CacheContent::Attachment(name) => name,
        CacheContent::SourceText => "source.txt",
    };
    if let Some(extension) = Path::new(display_name).extension().and_then(OsStr::to_str)
        && let Some(safe) = CACHE_EXTENSIONS
            .iter()
            .find(|safe| extension.eq_ignore_ascii_case(safe))
    {
        leaf[end] = b'.';
        end += 1;
        leaf[end..end + safe.len()].copy_from_slice(safe.as_bytes());
        end += safe.len();
    }
    let name = CStr::from_bytes_with_nul(&leaf[..=end]).expect("ASCII cache filename");
    let path = directory.path.join(OsStr::from_bytes(name.to_bytes()));
    let replace_corrupt = if let Some(index) = entries.iter().position(|entry| entry.path == path) {
        let entry = entries.swap_remove(index);
        if entry.bytes == length {
            let mut source = Source::open(&path)?;
            ensure!(
                private_regular_file(&source.file.metadata()?),
                "unsafe attachment cache entry"
            );
            let matches = copy_and_hash(&mut source.file, length, io::sink(), cancel)? == digest;
            source.verify()?;
            directory.verify()?;
            if matches {
                if matches!(content, CacheContent::SourceText) {
                    validate_source_text(&mut source.file, length, cancel)?;
                    source.verify()?;
                }
                make_room(&mut entries, budget, length)?;
                source.file.set_modified(SystemTime::now())?;
                check_cancel(cancel)?;
                return Ok(path);
            }
        }
        true
    } else {
        false
    };
    make_room(&mut entries, budget, length)?;
    if replace_corrupt {
        fs::remove_file(&path).context("discard corrupted attachment cache entry")?;
    }
    store(
        &directory,
        name,
        Publish::Cache,
        length,
        digest,
        cancel,
        |file| {
            let actual = receive(file)?;
            if matches!(content, CacheContent::SourceText) {
                validate_source_text(file, length, cancel)?;
            }
            file.set_modified(SystemTime::now())?;
            Ok(actual)
        },
    )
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
        assert!(!source.executable());
        source.file.set_len(0).unwrap();
        assert!(source.verify().is_err());
    }

    #[test]
    fn local_open_validates_digest_and_length() {
        let (_temp, root) = scratch();
        let path = root.join("source");
        fs::write(&path, b"test").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        let source = verified_source(&path, 4, digest(b"test"), &cancel).unwrap();
        assert!(source.executable());
        assert!(verified_source(&path, 3, digest(b"test"), &cancel).is_err());
        assert!(verified_source(&path, 4, digest(b"oops"), &cancel).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn local_open_and_copy_reject_bytes_beyond_the_reported_size() {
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
        assert!(verified_source(path, 0, digest(b""), &cancel).is_err());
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
        cache_verified(
            root,
            CacheContent::Attachment(name),
            length,
            digest,
            cancel,
            receive,
        )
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
    fn cache_keeps_only_normalized_handler_extensions() {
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
        let passive = open("photo.JPEG");
        assert_eq!(passive.extension(), Some(OsStr::new("jpeg")));
        assert_eq!(passive.file_stem().unwrap().len(), SHA256_HEX_LEN);
        let bare = open("no-extension");
        assert!(bare.extension().is_none());
        assert_eq!(bare.file_name(), passive.file_stem());
        for name in [
            "script.COMMAND",
            "page.HTML",
            "drawing.SVG",
            "launch.desktop",
        ] {
            assert_eq!(open(name), bare);
        }
        assert_eq!(open("document.PDF").extension(), Some(OsStr::new("pdf")));
        assert_eq!(open("run.LOG").extension(), Some(OsStr::new("log")));
    }

    #[test]
    fn markdown_cache_publishes_and_reuses_verified_handler_paths() {
        let (_temp, root) = scratch();
        let cache = root.join("cache");
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        let bytes = b"# Meeting notes\n";
        let expected = digest(bytes);
        let length = bytes.len() as u64;
        for (name, suffix) in [("Meeting Notes.MD", "md"), ("Plan.Markdown", "markdown")] {
            let leaf = format!("{:x}.{suffix}", Sha256::digest(bytes));
            assert!(
                cached_open(&cache, name, length, expected, &cancel, |output| {
                    write_bytes(output, b"# Other content\n")
                })
                .is_err()
            );
            assert!(!cache.join(&leaf).exists());
            let entry = cached_open(&cache, name, length, expected, &cancel, |output| {
                write_bytes(output, bytes)
            })
            .unwrap();
            assert_eq!(entry.parent(), Some(cache.as_path()));
            assert_eq!(entry.file_name(), Some(OsStr::new(&leaf)));
            assert_eq!(fs::read(&entry).unwrap(), bytes);
            let reused = cached_open(&cache, name, length, expected, &cancel, |_| {
                panic!("a verified Markdown cache hit must not invoke the receiver")
            })
            .unwrap();
            assert_eq!(entry, reused);
        }
    }

    #[test]
    fn source_open_publishes_only_verified_non_executable_txt() {
        let (_temp, root) = scratch();
        let cache = root.join("cache");
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        let mut script = b"#!/usr/bin/env python3\n# ".to_vec();
        script.resize(8191, b' ');
        script.extend_from_slice("夜\nprint('source, not execution')\n".as_bytes());
        let publish = |bytes: &[u8]| {
            cache_verified(
                &cache,
                CacheContent::SourceText,
                bytes.len() as u64,
                digest(bytes),
                &cancel,
                |file| write_bytes(file, bytes),
            )
        };
        let path = publish(&script).unwrap();
        assert_eq!(
            path,
            cache.join(format!("{:x}.txt", Sha256::digest(&script)))
        );
        assert_eq!(fs::read(&path).unwrap(), script);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7177, 0);
        let reused = cache_verified(
            &cache,
            CacheContent::SourceText,
            script.len() as u64,
            digest(&script),
            &cancel,
            |_| panic!("a verified source cache hit must not fetch again"),
        )
        .unwrap();
        assert_eq!(reused, path);

        script.push(0xc3);
        assert!(publish(&script).is_err());
        assert!(publish(b"\x7fELF").is_err());
        assert!(publish(b"<!DOCTYPE html>\n<script>example()</script>").is_err());
        let mut launcher = b"#!/usr/bin/env python3\n# ".to_vec();
        launcher.resize(8193, b' ');
        launcher.extend_from_slice(b"\n; launcher comment\n[Desktop Entry]\nType=Application\n");
        assert!(publish(&launcher).is_err());
        assert_eq!(fs::read_dir(cache).unwrap().count(), 1);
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
            cache_verified_with_budget(
                &cache,
                budget,
                CacheContent::Attachment(name),
                1,
                expected,
                &cancel,
                receive,
            )
        };
        let write = |output: &mut File| write_bytes(output, b"a");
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
        // Do not open a reader before the competing miss; this is a path-only handoff.
        refuses_other();
        assert_eq!(fs::read(&first).unwrap(), b"a");

        let expire = |path: &Path| File::open(path).unwrap().set_modified(UNIX_EPOCH).unwrap();
        expire(&first);
        let refreshed = open("renamed.png", abandon).unwrap();
        assert_eq!(refreshed, first);
        refuses_other();
        assert_eq!(fs::read(&refreshed).unwrap(), b"a");

        expire(&refreshed);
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
                CacheContent::Attachment("content"),
                bytes.len() as u64,
                digest(bytes),
                &cancel,
                |output| write_bytes(output, bytes),
            )
        };
        let first = add(b"aa").unwrap();
        assert!(add(b"bb").unwrap_err().to_string().contains("use Download"));
        assert_eq!(fs::read(&first).unwrap(), b"aa");
        File::open(&first)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        let second = add(b"bb").unwrap();
        assert!(!first.exists());
        add(b"").unwrap();
        assert!(add(b"x").is_err());
        File::open(second)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        add(b"x").unwrap();
        let cache_entries: Vec<_> = fs::read_dir(&cache).unwrap().collect();
        assert_eq!(cache_entries.len(), budget.entries);
        assert!(
            cache_entries
                .into_iter()
                .map(|entry| entry.unwrap().metadata().unwrap().len())
                .sum::<u64>()
                <= budget.bytes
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
            cached_open_with_budget(
                &cache,
                budget,
                "content",
                bytes.len() as u64,
                digest(bytes),
                &cancel,
                |output| receive(output, bytes),
            )
        };
        let eligible = open(b"aa", write_bytes).unwrap();
        let protected = open(b"bb", write_bytes).unwrap();
        let expire = |path| File::open(path).unwrap().set_modified(UNIX_EPOCH).unwrap();
        expire(&eligible);
        let error = open(b"ccc", |_, _| panic!("the receiver must not start")).unwrap_err();
        assert!(error.to_string().contains("use Download"));
        assert_eq!(fs::read(&eligible).unwrap(), b"aa");
        assert_eq!(fs::read(&protected).unwrap(), b"bb");

        expire(&protected);
        let replacement = open(b"ccc", write_bytes).unwrap();
        assert!(!eligible.exists());
        assert!(!protected.exists());
        assert_eq!(fs::read(replacement).unwrap(), b"ccc");
    }

    #[test]
    fn cache_is_busy_during_receipt_and_cleans_abandoned_staging() {
        let (_temp, root) = scratch();
        let cache = root.join("cache");
        let incoming = cache.join(".incoming");
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&incoming)
            .unwrap();
        fs::write(incoming.join("payload"), b"abandoned").unwrap();
        let token = CancellationToken::new();
        let cancel = TransferCancellation::new(&token);
        cached_open(&cache, "a.txt", 1, digest(b"a"), &cancel, |output| {
            let busy = cached_open(&cache, "b.txt", 1, digest(b"b"), &cancel, |_| {
                panic!("the second receiver must not start")
            });
            assert_eq!(busy.unwrap_err().to_string(), "attachment cache is busy");
            write_bytes(output, b"a")
        })
        .unwrap();
        assert_eq!(fs::read_dir(&cache).unwrap().count(), 1);
    }
}
