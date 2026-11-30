use std::{
    collections::HashMap,
    ffi::{CStr, OsStr},
    fs::{self, File, Metadata, OpenOptions, Permissions},
    io::{self, Write},
    os::fd::{AsRawFd, FromRawFd},
    os::unix::ffi::OsStrExt,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, OnceLock, Weak},
};

use anyhow::{Context, Result, ensure};
use bkpr_protocol::channels::{
    AttachmentFile, AttachmentId, MANAGED_ARTIFACT_MARKER, MAX_FILE_ATTACHMENT_BYTES,
};
use sha2::{Digest, Sha256, digest::Output};
use tempfile::NamedTempFile;
use uuid::Uuid;

const DIRECTORY: &str = "channel-artifacts";
const STAGING_PREFIX: &str = ".pending-";
const CONTENT_PREFIX_BYTES: usize = 256;
const MAX_EXTENSION_BYTES: usize = 16;
const LEAF_BUFFER_BYTES: usize = uuid::fmt::Hyphenated::LENGTH + 1 + MAX_EXTENSION_BYTES + 1;
/// Minimum available headroom used by the attachment admission budget.
pub(super) const DISK_RESERVE: u64 = 256 << 20;

static DISK_VOLUMES: LazyLock<Mutex<HashMap<u64, Weak<DiskVolume>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Shared attachment disk budget for one filesystem device.
pub(super) struct DiskVolume {
    device: u64,
    budget: Mutex<DiskBudget>,
}

#[derive(Default)]
struct DiskBudget {
    unwritten: u64,
    written: u128,
}

impl DiskBudget {
    fn reserve(&mut self, available: u64, written_at_probe: u128, bytes: u64) -> Result<()> {
        // A write credited during the probe might not be reflected in its free-space sample.
        let concurrent_writes = self.written - written_at_probe;
        let needed = u128::from(DISK_RESERVE) + u128::from(self.unwritten) + u128::from(bytes);
        ensure!(
            needed <= u128::from(available).saturating_sub(concurrent_writes),
            "insufficient free disk for attachment"
        );
        self.unwritten += bytes;
        Ok(())
    }

    fn record_write(&mut self, bytes: u64) {
        self.unwritten -= bytes;
        self.written += u128::from(bytes);
    }
}

impl DiskVolume {
    /// Gets the shared budget for the device containing the actual write target.
    pub(super) fn shared(device: u64) -> Arc<Self> {
        let mut volumes = DISK_VOLUMES.lock().unwrap();
        if let Some(volume) = volumes.get(&device).and_then(Weak::upgrade) {
            return volume;
        }
        let volume = Arc::new(Self {
            device,
            budget: Mutex::default(),
        });
        volumes.insert(device, Arc::downgrade(&volume));
        volume
    }

    /// Admits unwritten payload bytes using a fresh free-space sample taken outside the lock.
    pub(super) fn reserve(
        self: &Arc<Self>,
        bytes: u64,
        probe: impl FnOnce() -> Result<u64>,
    ) -> Result<DiskReservation> {
        let written_at_probe = self.budget.lock().unwrap().written;
        let available = probe()?;
        self.budget
            .lock()
            .unwrap()
            .reserve(available, written_at_probe, bytes)?;
        Ok(DiskReservation {
            volume: Arc::clone(self),
            unwritten: bytes,
        })
    }
}

impl Drop for DiskVolume {
    fn drop(&mut self) {
        let mut volumes = DISK_VOLUMES.lock().unwrap();
        if volumes
            .get(&self.device)
            .is_some_and(|volume| volume.strong_count() == 0)
        {
            volumes.remove(&self.device);
        }
    }
}

/// Unwritten payload bytes that are released on drop if not recorded as written.
pub(super) struct DiskReservation {
    volume: Arc<DiskVolume>,
    unwritten: u64,
}

impl DiskReservation {
    /// Accounts for bytes written since admission so concurrent probes cannot miss them.
    pub(super) fn record_write(&mut self, bytes: u64) {
        if bytes != 0 {
            self.volume.budget.lock().unwrap().record_write(bytes);
            self.unwritten -= bytes;
        }
    }

    fn release_remaining(&mut self) {
        if self.unwritten != 0 {
            let mut budget = self.volume.budget.lock().unwrap();
            budget.unwritten -= std::mem::take(&mut self.unwritten);
        }
    }
}

impl Drop for DiskReservation {
    fn drop(&mut self) {
        self.release_remaining();
    }
}

fn available_bytes(file: &File) -> Result<u64> {
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the descriptor is live and stats points to writable storage for fstatvfs.
    if unsafe { libc::fstatvfs(file.as_raw_fd(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error()).context("inspect channel artifact free disk space");
    }
    // SAFETY: fstatvfs succeeded and initialized stats.
    let stats = unsafe { stats.assume_init() };
    let available = u128::from(stats.f_bavail) * u128::from(stats.f_frsize);
    Ok(u64::try_from(available).unwrap_or(u64::MAX))
}

/// Private on-disk snapshots for one session. The channel store owns their retention policy.
#[derive(Clone)]
pub(super) struct Artifacts(Arc<Directory>);

struct Directory {
    path: PathBuf,
    file: File,
    device: u64,
    inode: u64,
    volume: OnceLock<Arc<DiskVolume>>,
}

impl Artifacts {
    /// Opens or creates the private snapshot directory under an existing private session root.
    pub(super) fn open(root: &Path) -> Result<Self> {
        let root: PathBuf = std::path::absolute(root)?.components().collect();
        let (session, session_metadata) = open_directory(&root)?;
        let canonical_root = root.canonicalize()?;
        check_directory(
            &canonical_root,
            session_metadata.dev(),
            session_metadata.ino(),
        )?;
        let path = canonical_root.join(DIRECTORY);
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error).context("create channel artifact directory"),
        }
        let (file, metadata) = open_directory(&path)?;
        ensure_owner_marker(&file)?;
        session
            .sync_all()
            .context("sync channel session directory")?;
        Ok(Self(Arc::new(Directory {
            path,
            file,
            device: metadata.dev(),
            inode: metadata.ino(),
            volume: OnceLock::new(),
        })))
    }

    /// Starts a temporary snapshot for a canonical UUID and reserves shared disk headroom.
    /// The length is at most 1 GiB; only a short ASCII alphanumeric extension is used on disk.
    pub(super) fn start(
        &self,
        id: &str,
        length: u64,
        display_name: &str,
    ) -> Result<ArtifactWriter> {
        self.start_with_probe(id, length, display_name, available_bytes)
    }

    /// Starts a snapshot using the supplied free-space probe on its temporary file.
    pub(super) fn start_with_probe(
        &self,
        id: &str,
        length: u64,
        display_name: &str,
        probe: impl FnOnce(&File) -> Result<u64>,
    ) -> Result<ArtifactWriter> {
        ensure!(
            length <= MAX_FILE_ATTACHMENT_BYTES,
            "channel artifact exceeds 1 GiB"
        );
        let path = self.0.artifact_path(id, display_name)?;
        let temporary = tempfile::Builder::new()
            .prefix(STAGING_PREFIX)
            .suffix(id)
            .rand_bytes(0)
            .permissions(Permissions::from_mode(0o600))
            .tempfile_in(&self.0.path)
            .context("create temporary channel artifact")?;
        let device = temporary.as_file().metadata()?.dev();
        if device != self.0.device {
            // Overlay directories and their newly created files can report different devices.
            self.0.check()?;
        }
        let volume = self.0.volume.get_or_init(|| DiskVolume::shared(device));
        ensure!(
            volume.device == device,
            "channel artifact filesystem changed"
        );
        let reservation = volume.reserve(length, || probe(temporary.as_file()))?;
        Ok(ArtifactWriter {
            temporary: Some(temporary),
            reservation,
            directory: Arc::clone(&self.0),
            path,
            length,
            written: 0,
            sha256: Sha256::new(),
            prefix: [0; CONTENT_PREFIX_BYTES],
        })
    }

    /// Returns the absolute path of an existing private, read-only regular snapshot.
    /// Pass the display name used when starting the writer.
    #[cfg(test)]
    pub(super) fn path(&self, id: &str, display_name: &str) -> Result<PathBuf> {
        let path = self.0.artifact_path(id, display_name)?;
        let metadata = fs::symlink_metadata(&path).context("inspect channel artifact")?;
        check_snapshot(&metadata)?;
        Ok(path)
    }

    /// Pin the canonical private artifact and verify its committed identity and extent.
    pub(super) fn open_snapshot(
        &self,
        id: &AttachmentId,
        file: &AttachmentFile,
        byte_len: u32,
        stamp: &[u8; 40],
    ) -> Result<File> {
        let id = id.as_ref();
        ensure!(
            file.host_path == self.0.artifact_path(id, &file.display_name)?,
            "attachment snapshot identity changed"
        );
        let (reader, metadata) = self.open_reader(id, &file.display_name)?;
        ensure!(
            metadata.len() == u64::from(byte_len) && &file_stamp(&metadata) == stamp,
            "attachment snapshot changed"
        );
        Ok(reader)
    }

    pub(super) fn open_reader(&self, id: &str, display_name: &str) -> Result<(File, Metadata)> {
        let mut leaf = [0; LEAF_BUFFER_BYTES];
        let leaf = artifact_name(id, display_name, &mut leaf)?;
        self.0.check()?;
        // SAFETY: the checked directory is open and the filename is NUL-terminated.
        let fd = unsafe {
            libc::openat(
                self.0.file.as_raw_fd(),
                leaf.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error()).context("open channel artifact for reading");
        }
        // SAFETY: openat returned a fresh owned descriptor.
        let file = unsafe { File::from_raw_fd(fd) };
        let metadata = file.metadata()?;
        check_snapshot(&metadata)?;
        Ok((file, metadata))
    }

    /// Unlinks the checked snapshot for the original display name; absence is a no-op.
    pub(super) fn remove(&self, id: &str, display_name: &str) -> Result<()> {
        self.0
            .remove(&self.0.artifact_path(id, display_name)?, check_snapshot)
    }

    /// Unlinks the exact staging name recorded for an interrupted publication.
    pub(super) fn remove_pending(&self, id: &str) -> Result<()> {
        check_id(id)?;
        let mut leaf = [0; STAGING_PREFIX.len() + uuid::fmt::Hyphenated::LENGTH];
        leaf[..STAGING_PREFIX.len()].copy_from_slice(STAGING_PREFIX.as_bytes());
        leaf[STAGING_PREFIX.len()..].copy_from_slice(id.as_bytes());
        self.0.remove(&self.0.checked_path(&leaf)?, check_pending)
    }

    /// Checks whether two display names map to the same snapshot name for this ID.
    pub(super) fn same_leaf(&self, id: &str, a: &str, b: &str) -> Result<bool> {
        let mut a_leaf = [0; LEAF_BUFFER_BYTES];
        let mut b_leaf = [0; LEAF_BUFFER_BYTES];
        Ok(artifact_name(id, a, &mut a_leaf)? == artifact_name(id, b, &mut b_leaf)?)
    }

    /// Makes a completed batch of snapshot removals durable.
    pub(super) fn sync_removals(&self) -> Result<()> {
        self.0.sync()
    }
}

impl Directory {
    fn check(&self) -> Result<()> {
        check_directory(&self.path, self.device, self.inode)
    }

    fn artifact_path(&self, id: &str, display_name: &str) -> Result<PathBuf> {
        let mut leaf = [0; LEAF_BUFFER_BYTES];
        self.checked_path(artifact_name(id, display_name, &mut leaf)?.to_bytes())
    }

    fn checked_path(&self, leaf: &[u8]) -> Result<PathBuf> {
        self.check()?;
        let mut path = PathBuf::with_capacity(self.path.as_os_str().len() + 1 + leaf.len());
        path.push(&self.path);
        path.push(OsStr::from_bytes(leaf));
        Ok(path)
    }

    fn remove(&self, path: &Path, check: impl FnOnce(&Metadata) -> Result<()>) -> Result<()> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                check(&metadata)?;
                self.unlink(path)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("inspect channel artifact for removal"),
        }
    }

    fn unlink(&self, path: &Path) -> Result<()> {
        let bytes = path
            .file_name()
            .context("missing channel artifact filename")?
            .as_bytes();
        let mut leaf = [0; LEAF_BUFFER_BYTES];
        ensure!(
            bytes.len() < leaf.len(),
            "invalid channel artifact filename"
        );
        leaf[..bytes.len()].copy_from_slice(bytes);
        let name = CStr::from_bytes_with_nul(&leaf[..=bytes.len()])?;
        // SAFETY: the directory descriptor and NUL-terminated name remain live.
        if unsafe { libc::unlinkat(self.file.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::NotFound {
                return Err(error).context("remove channel artifact file");
            }
        }
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        self.file
            .sync_all()
            .context("sync channel artifact directory")
    }
}

fn open_directory(path: &Path) -> Result<(File, Metadata)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)
        .context("open channel artifact storage directory")?;
    let metadata = file.metadata()?;
    ensure!(
        private_directory(&metadata),
        "unsafe channel artifact directory"
    );
    Ok((file, metadata))
}

fn ensure_owner_marker(directory: &File) -> Result<()> {
    const MARKER_MODE: libc::c_uint = 0o400;
    let open_marker = |flags| {
        let fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                MANAGED_ARTIFACT_MARKER.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC | flags,
                MARKER_MODE,
            )
        };
        if fd == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(unsafe { File::from_raw_fd(fd) })
        }
    };
    let marker = match open_marker(libc::O_CREAT | libc::O_EXCL) {
        Ok(file) => {
            file.set_permissions(Permissions::from_mode(MARKER_MODE))?;
            file
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            open_marker(0).context("open channel artifact ownership marker")?
        }
        Err(error) => return Err(error).context("create channel artifact ownership marker"),
    };
    let metadata = marker.metadata()?;
    check_snapshot(&metadata).context("unsafe channel artifact ownership marker")?;
    ensure!(
        metadata.len() == 0,
        "nonempty channel artifact ownership marker"
    );
    marker
        .sync_all()
        .context("sync channel artifact ownership marker")?;
    directory
        .sync_all()
        .context("sync channel artifact directory")
}

fn check_directory(path: &Path, device: u64, inode: u64) -> Result<()> {
    let metadata = fs::symlink_metadata(path).context("inspect channel artifact directory")?;
    ensure!(
        private_directory(&metadata) && metadata.dev() == device && metadata.ino() == inode,
        "unsafe or replaced channel artifact directory"
    );
    Ok(())
}

fn private_directory(metadata: &Metadata) -> bool {
    metadata.is_dir()
        && metadata.uid() == unsafe { libc::geteuid() }
        && metadata.mode() & 0o077 == 0
}

fn check_artifact(metadata: &Metadata) -> Result<()> {
    ensure!(
        metadata.is_file()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o7777 == 0o400
            && metadata.len() <= MAX_FILE_ATTACHMENT_BYTES,
        "unsafe channel artifact file"
    );
    Ok(())
}

fn check_snapshot(metadata: &Metadata) -> Result<()> {
    check_artifact(metadata)?;
    ensure!(metadata.nlink() == 1, "linked channel artifact");
    Ok(())
}

fn check_pending(metadata: &Metadata) -> Result<()> {
    let mode = metadata.mode() & 0o7777;
    // A crash in tempfile's no-replace fallback can leave both names for an orphan.
    ensure!(
        metadata.is_file()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.len() <= MAX_FILE_ATTACHMENT_BYTES
            && mode & !0o600 == 0
            && (metadata.nlink() == 1 || (metadata.nlink() == 2 && mode == 0o400)),
        "unsafe channel staging file"
    );
    Ok(())
}

/// Identifies the checked inode and its exact length and change time.
pub(super) fn file_stamp(metadata: &Metadata) -> [u8; 40] {
    let mut stamp = [0; 40];
    stamp[..8].copy_from_slice(&metadata.dev().to_le_bytes());
    stamp[8..16].copy_from_slice(&metadata.ino().to_le_bytes());
    stamp[16..24].copy_from_slice(&metadata.len().to_le_bytes());
    stamp[24..32].copy_from_slice(&metadata.ctime().to_le_bytes());
    stamp[32..].copy_from_slice(&metadata.ctime_nsec().to_le_bytes());
    stamp
}

/// Rejects IDs that are not lowercase hyphenated UUIDs before recording an artifact intent.
pub(super) fn check_id(id: &str) -> Result<()> {
    let uuid = Uuid::parse_str(id).context("invalid channel artifact UUID")?;
    ensure!(
        uuid.hyphenated().encode_lower(&mut Uuid::encode_buffer()) == id,
        "channel artifact UUID must be canonical"
    );
    Ok(())
}

fn artifact_name<'a>(
    id: &str,
    display_name: &str,
    buffer: &'a mut [u8; LEAF_BUFFER_BYTES],
) -> Result<&'a CStr> {
    check_id(id)?;
    let mut end = id.len();
    buffer[..end].copy_from_slice(id.as_bytes());
    if let Some(extension) = display_extension(display_name).filter(|ext| storage_extension(ext)) {
        buffer[end] = b'.';
        let start = end + 1;
        end = start + extension.len();
        for (slot, byte) in buffer[start..end].iter_mut().zip(extension.bytes()) {
            *slot = byte.to_ascii_lowercase();
        }
    }
    buffer[end] = 0;
    Ok(CStr::from_bytes_with_nul(&buffer[..=end])?)
}

fn display_extension(name: &str) -> Option<&str> {
    let (_, extension) = name.trim_end_matches([' ', '.']).rsplit_once('.')?;
    Some(extension)
}

fn storage_extension(extension: &str) -> bool {
    !extension.is_empty()
        && extension.len() <= MAX_EXTENSION_BYTES
        && extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// Bounded streaming snapshot writer. Dropping it before publication removes the temporary file.
pub(super) struct ArtifactWriter {
    temporary: Option<NamedTempFile>,
    reservation: DiskReservation,
    directory: Arc<Directory>,
    path: PathBuf,
    length: u64,
    written: u64,
    sha256: Sha256,
    prefix: [u8; CONTENT_PREFIX_BYTES],
}

impl ArtifactWriter {
    /// Verifies the exact length and lowercase SHA-256, then durably publishes without replacing.
    pub(super) fn finish(self, expected_sha256: &str) -> Result<PublishedArtifact> {
        Ok(self.finish_inner(Some(expected_sha256))?.0)
    }

    /// Durably publishes the exact-length snapshot and returns its computed lowercase SHA-256.
    pub(super) fn finish_computed(self) -> Result<(PublishedArtifact, String)> {
        let (artifact, digest) = self.finish_inner(None)?;
        Ok((artifact, format!("{digest:x}")))
    }

    fn finish_inner(
        self,
        expected_sha256: Option<&str>,
    ) -> Result<(PublishedArtifact, Output<Sha256>)> {
        let temporary = self.temporary.context("channel artifact writer failed")?;
        ensure!(self.written == self.length, "incomplete channel artifact");
        let digest = self.sha256.finalize();
        if let Some(expected) = expected_sha256 {
            let expected = expected.as_bytes();
            let hex = b"0123456789abcdef";
            ensure!(
                expected.len() == digest.len() * 2
                    && digest
                        .iter()
                        .zip(expected.chunks_exact(2))
                        .all(|(&byte, digits)| {
                            digits == [hex[(byte >> 4) as usize], hex[(byte & 15) as usize]]
                        }),
                "channel artifact SHA-256 mismatch"
            );
        }
        temporary
            .as_file()
            .set_permissions(Permissions::from_mode(0o400))?;
        temporary
            .as_file()
            .sync_all()
            .context("sync channel artifact bytes")?;
        self.directory.check()?;
        let file = temporary
            .persist_noclobber(&self.path)
            .map_err(|error| error.error)
            .context("publish channel artifact")?;
        let prefix = &self.prefix[..self.written.min(CONTENT_PREFIX_BYTES as u64) as usize];
        let mut published = PublishedArtifact {
            directory: self.directory,
            path: self.path,
            content: executable_content(prefix),
            stamp: [0; 40],
            rollback: true,
        };
        published.directory.sync()?;
        let metadata = file.metadata()?;
        check_snapshot(&metadata)?;
        ensure!(
            metadata.len() == self.length,
            "channel artifact length changed"
        );
        published.stamp = file_stamp(&metadata);
        Ok((published, digest))
    }

    fn temporary(&mut self) -> io::Result<&mut NamedTempFile> {
        self.temporary
            .as_mut()
            .ok_or_else(|| io::Error::other("channel artifact writer failed"))
    }

    fn discard(&mut self) {
        self.temporary = None;
        self.reservation.release_remaining();
    }

    fn record_result<T>(&mut self, result: io::Result<T>) -> io::Result<T> {
        if let Err(error) = &result
            && error.kind() != io::ErrorKind::Interrupted
        {
            self.discard();
        }
        result
    }
}

impl Write for ArtifactWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.length - self.written {
            self.discard();
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "channel artifact exceeds declared length",
            ));
        }
        let result = self.temporary()?.write(bytes).and_then(|count| {
            if count == 0 && !bytes.is_empty() {
                Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "write channel artifact",
                ))
            } else {
                Ok(count)
            }
        });
        let count = self.record_result(result)?;
        self.reservation.record_write(count as u64);
        self.sha256.update(&bytes[..count]);
        if self.written < CONTENT_PREFIX_BYTES as u64 {
            let start = self.written as usize;
            let end = CONTENT_PREFIX_BYTES.min(start + count);
            self.prefix[start..end].copy_from_slice(&bytes[..end - start]);
        }
        self.written += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        let result = self.temporary()?.flush();
        self.record_result(result)
    }
}

/// Durable snapshot with rollback armed until its metadata has committed.
pub(super) struct PublishedArtifact {
    directory: Arc<Directory>,
    path: PathBuf,
    content: ExecutableContent,
    stamp: [u8; 40],
    rollback: bool,
}

impl PublishedArtifact {
    /// Returns the absolute path to the immutable snapshot on the owning host.
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the checked inode stamp recorded after durable publication.
    pub(super) fn stamp(&self) -> &[u8; 40] {
        &self.stamp
    }

    /// Flags executable or launcher artifacts, except source labels that can be copied as text.
    pub(super) fn download_only(&self, display_name: &str, mime_type: &str) -> bool {
        if matches!(self.content, ExecutableContent::Restricted) {
            return true;
        }
        if bkpr_protocol::channels::is_source_text_label(display_name, mime_type) {
            return false;
        }
        if matches!(self.content, ExecutableContent::Script)
            || display_extension(display_name).is_some_and(|extension| {
                EXECUTABLE_EXTENSIONS
                    .iter()
                    .any(|candidate| extension.eq_ignore_ascii_case(candidate))
            })
        {
            return true;
        }
        let mime = mime_type.split(';').next().unwrap_or_default().trim_ascii();
        EXECUTABLE_MIME_TYPES
            .iter()
            .any(|candidate| mime.eq_ignore_ascii_case(candidate))
    }

    /// Hands rollback to the durable intent before a potentially ambiguous SQLite commit.
    pub(super) fn retain(&mut self) {
        self.rollback = false;
    }
}

impl Drop for PublishedArtifact {
    fn drop(&mut self) {
        if self.rollback && self.directory.unlink(&self.path).is_ok() {
            let _ = self.directory.sync();
        }
    }
}

const EXECUTABLE_EXTENSIONS: &[&str] = &[
    "app",
    "appimage",
    "applescript",
    "bat",
    "bin",
    "class",
    "cmd",
    "com",
    "command",
    "deb",
    "desktop",
    "dll",
    "dmg",
    "dylib",
    "elf",
    "exe",
    "hta",
    "inetloc",
    "jar",
    "js",
    "jse",
    "lnk",
    "msi",
    "msp",
    "pkg",
    "pl",
    "ps1",
    "psm1",
    "py",
    "rb",
    "reg",
    "rpm",
    "run",
    "scpt",
    "scr",
    "sh",
    "so",
    "url",
    "vb",
    "vbe",
    "vbs",
    "wasm",
    "webloc",
    "workflow",
    "wsf",
    "wsh",
];

const EXECUTABLE_MIME_TYPES: &[&str] = &[
    "application/javascript",
    "application/vnd.apple.installer+xml",
    "application/vnd.microsoft.portable-executable",
    "application/wasm",
    "application/x-applescript",
    "application/x-apple-diskimage",
    "application/x-deb",
    "application/x-desktop",
    "application/x-dosexec",
    "application/x-executable",
    "application/x-jar",
    "application/x-mach-binary",
    "application/x-ms-shortcut",
    "application/x-msdos-program",
    "application/x-msdownload",
    "application/x-msi",
    "application/x-pie-executable",
    "application/x-rpm",
    "application/x-sharedlib",
    "application/x-shellscript",
    "text/javascript",
    "text/x-shellscript",
];

enum ExecutableContent {
    Ordinary,
    Script,
    Restricted,
}

fn executable_content(prefix: &[u8]) -> ExecutableContent {
    if prefix.starts_with(b"MZ")
        || matches!(
            prefix.get(..4),
            Some(
                b"\x7fELF"
                    | b"\0asm"
                    | b"\xfe\xed\xfa\xce"
                    | b"\xce\xfa\xed\xfe"
                    | b"\xfe\xed\xfa\xcf"
                    | b"\xcf\xfa\xed\xfe"
                    | b"\xca\xfe\xba\xbe"
                    | b"\xbe\xba\xfe\xca"
                    | b"\xca\xfe\xba\xbf"
                    | b"\xbf\xba\xfe\xca"
            )
        )
        || prefix.starts_with(b"L\0\0\0\x01\x14\x02\0\0\0\0\0\xc0\0\0\0\0\0\0F")
    {
        return ExecutableContent::Restricted;
    }
    let text = prefix.strip_prefix(b"\xef\xbb\xbf").unwrap_or(prefix);
    if text
        .split(|&byte| byte == b'\n')
        .map(<[u8]>::trim_ascii)
        .find(|line| !line.is_empty() && !line.starts_with(b"#") && !line.starts_with(b";"))
        .is_some_and(|line| {
            [
                b"[Desktop Entry]".as_slice(),
                b"[KDE Desktop Entry]",
                b"[InternetShortcut]",
            ]
            .into_iter()
            .any(|group| line.eq_ignore_ascii_case(group))
        })
    {
        ExecutableContent::Restricted
    } else if text.starts_with(b"#!") {
        ExecutableContent::Script
    } else {
        ExecutableContent::Ordinary
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read, os::unix::fs::symlink};

    const DISPLAY_NAME: &str = "original filename.TXT";

    fn private_root() -> tempfile::TempDir {
        tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .unwrap()
    }

    fn digest(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn publish(artifacts: &Artifacts, id: &str, bytes: &[u8]) -> PublishedArtifact {
        let mut writer = artifacts
            .start(id, bytes.len() as u64, DISPLAY_NAME)
            .unwrap();
        for chunk in bytes.chunks(3) {
            writer.write_all(chunk).unwrap();
        }
        writer.finish(&digest(bytes)).unwrap()
    }

    #[test]
    fn disk_admission_shares_headroom_without_charging_completed_writes_twice() {
        let volume = DiskVolume::shared(u64::MAX);
        let another_session = DiskVolume::shared(u64::MAX);
        let other_volume = DiskVolume::shared(u64::MAX - 1);
        let free = DISK_RESERVE + 100;
        let mut upload = volume.reserve(80, || Ok(free)).unwrap();
        assert!(another_session.reserve(21, || Ok(free)).is_err());
        assert!(other_volume.reserve(100, || Ok(free)).is_ok());

        let stale = another_session.reserve(21, || {
            upload.record_write(60);
            Ok(free)
        });
        assert!(stale.is_err());
        let fresh = || Ok(free - 60);
        let _another_upload = another_session.reserve(20, fresh).unwrap();
        assert!(volume.reserve(1, fresh).is_err());
        drop(upload);
        assert!(volume.reserve(20, fresh).is_ok());
    }

    #[test]
    fn snapshots_are_private_read_only_and_retained_only_on_commit() {
        let root = private_root();
        let artifacts = Artifacts::open(root.path()).unwrap();
        let id = Uuid::new_v4().to_string();
        let bytes = b"immutable contents";
        let path = {
            let published = publish(&artifacts, &id, bytes);
            let path = artifacts.path(&id, DISPLAY_NAME).unwrap();
            assert_eq!(published.path(), path);
            assert!(path.is_absolute());
            assert_eq!(
                published.stamp(),
                &file_stamp(&fs::metadata(&path).unwrap())
            );
            assert_eq!(path.file_stem().unwrap(), id.as_str());
            assert_eq!(path.extension().unwrap(), "txt");
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o400);
            path
        };
        assert!(!path.exists());
        let mut published = publish(&artifacts, &id, bytes);
        published.retain();
        assert_eq!(artifacts.path(&id, DISPLAY_NAME).unwrap(), path);
        let (mut reader, _) = artifacts.open_reader(&id, DISPLAY_NAME).unwrap();
        artifacts.remove(&id, DISPLAY_NAME).unwrap();
        artifacts.remove(&id, DISPLAY_NAME).unwrap();
        artifacts.sync_removals().unwrap();
        assert!(!path.exists());
        let mut contents = Vec::new();
        reader.read_to_end(&mut contents).unwrap();
        assert_eq!(contents, bytes);
    }

    #[test]
    fn labels_do_not_create_storage_collisions_or_allow_path_components() {
        let root = private_root();
        let artifacts = Artifacts::open(root.path()).unwrap();
        let one = Uuid::new_v4().to_string();
        assert!(
            artifacts
                .same_leaf(&one, DISPLAY_NAME, "other.txt")
                .unwrap()
        );
        assert!(
            !artifacts
                .same_leaf(&one, DISPLAY_NAME, "other.pdf")
                .unwrap()
        );
        let two = Uuid::new_v4().to_string();
        let first = publish(&artifacts, &one, b"first");
        let second = publish(&artifacts, &two, b"second");
        assert_ne!(first.path(), second.path());
        assert_eq!(fs::read(first.path()).unwrap(), b"first");
        assert_eq!(fs::read(second.path()).unwrap(), b"second");

        for name in ["bad.ext/target", "name.é", "name.verylongextension"] {
            let id = Uuid::new_v4().to_string();
            let writer = artifacts.start(&id, 0, name).unwrap();
            let (snapshot, sha256) = writer.finish_computed().unwrap();
            assert_eq!(sha256, digest(b""));
            assert_eq!(snapshot.path().file_name().unwrap(), id.as_str());
            assert_eq!(snapshot.path().parent(), first.path().parent());
        }
    }

    #[test]
    fn bad_lengths_digests_and_abandoned_writers_leave_no_snapshots() {
        let root = private_root();
        let artifacts = Artifacts::open(root.path()).unwrap();
        let id = Uuid::new_v4().to_string();
        assert!(artifacts.start("../x", 0, DISPLAY_NAME).is_err());
        assert!(
            artifacts
                .start(&id, MAX_FILE_ATTACHMENT_BYTES + 1, DISPLAY_NAME)
                .is_err()
        );
        drop(artifacts.start(&id, 3, DISPLAY_NAME).unwrap());
        assert!(artifacts.path(&id, DISPLAY_NAME).is_err());

        let mut writer = artifacts.start(&id, 3, DISPLAY_NAME).unwrap();
        writer.write_all(b"ab").unwrap();
        assert!(writer.finish(&digest(b"ab")).is_err());
        let mut writer = artifacts.start(&id, 3, DISPLAY_NAME).unwrap();
        writer.write_all(b"abc").unwrap();
        assert!(writer.write_all(b"d").is_err());
        assert!(writer.finish(&digest(b"abc")).is_err());
        let mut writer = artifacts.start(&id, 3, DISPLAY_NAME).unwrap();
        writer.write_all(b"abc").unwrap();
        assert!(writer.finish(&digest(b"abd")).is_err());
        let mut writer = artifacts.start(&id, 3, DISPLAY_NAME).unwrap();
        writer.write_all(b"abc").unwrap();
        assert!(writer.finish(&digest(b"abc").to_ascii_uppercase()).is_err());
        let mut writer = artifacts.start(&id, 3, DISPLAY_NAME).unwrap();
        writer.write_all(b"ab").unwrap();
        drop(writer);
        drop(publish(&artifacts, &id, b""));
        assert!(
            fs::read_dir(root.path().join(DIRECTORY))
                .unwrap()
                .all(|entry| entry.unwrap().file_name().as_bytes()
                    == MANAGED_ARTIFACT_MARKER.to_bytes())
        );
    }

    #[test]
    fn existing_snapshot_is_never_replaced() {
        let root = private_root();
        let artifacts = Artifacts::open(root.path()).unwrap();
        let id = Uuid::new_v4().to_string();
        publish(&artifacts, &id, b"before").retain();
        let mut writer = artifacts.start(&id, 5, "different label.TXT").unwrap();
        writer.write_all(b"after").unwrap();
        assert!(writer.finish(&digest(b"after")).is_err());
        assert_eq!(
            fs::read(artifacts.path(&id, DISPLAY_NAME).unwrap()).unwrap(),
            b"before"
        );
    }

    #[test]
    fn targeted_removal_cleans_interrupted_staging_and_linked_publication() {
        let root = private_root();
        let artifacts = Artifacts::open(root.path()).unwrap();
        let directory = root.path().join(DIRECTORY);
        let orphan = Uuid::new_v4().to_string();
        let interrupted = Uuid::new_v4().to_string();
        let staged = directory.join(format!("{STAGING_PREFIX}{interrupted}"));
        let alias = directory.join(format!("{STAGING_PREFIX}{orphan}"));

        let mut published = publish(&artifacts, &orphan, b"orphan");
        fs::hard_link(published.path(), &alias).unwrap();
        published.retain();
        let (_, path) = artifacts
            .start(&interrupted, 0, DISPLAY_NAME)
            .unwrap()
            .temporary
            .unwrap()
            .keep()
            .unwrap();
        assert_eq!(path, staged);

        artifacts.remove_pending(&interrupted).unwrap();
        artifacts.remove_pending(&orphan).unwrap();
        artifacts.remove(&orphan, DISPLAY_NAME).unwrap();
        artifacts.sync_removals().unwrap();
        assert!(!staged.exists());
        assert!(!alias.exists());
        assert!(artifacts.path(&orphan, DISPLAY_NAME).is_err());
    }

    #[test]
    fn existing_private_directory_is_marked_without_disturbing_its_originals() {
        let root = private_root();
        let directory = root.path().join(DIRECTORY);
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let id = Uuid::new_v4().to_string();
        let original = directory.join(format!("{id}.txt"));
        fs::write(&original, b"immutable").unwrap();
        fs::set_permissions(&original, Permissions::from_mode(0o400)).unwrap();

        let artifacts = Artifacts::open(root.path()).unwrap();
        assert_eq!(artifacts.path(&id, DISPLAY_NAME).unwrap(), original);
        assert_eq!(fs::read(&original).unwrap(), b"immutable");
        let marker = directory.join(OsStr::from_bytes(MANAGED_ARTIFACT_MARKER.to_bytes()));
        let metadata = fs::symlink_metadata(&marker).unwrap();
        assert!(metadata.is_file());
        assert_eq!(metadata.len(), 0);
        assert_eq!(metadata.mode() & 0o7777, 0o400);
        drop(artifacts);

        let reopened = Artifacts::open(root.path()).unwrap();
        assert_eq!(fs::symlink_metadata(&marker).unwrap().ino(), metadata.ino());
        drop(reopened);
        fs::remove_file(&marker).unwrap();
        symlink(&original, &marker).unwrap();
        assert!(Artifacts::open(root.path()).is_err());
        assert_eq!(fs::read(original).unwrap(), b"immutable");
    }

    #[test]
    fn rejects_untrusted_storage_directories_and_symlink_entries() {
        let root = private_root();
        let other = private_root();
        let artifact_root = root.path().join(DIRECTORY);
        symlink(other.path(), &artifact_root).unwrap();
        assert!(Artifacts::open(root.path()).is_err());
        assert!(Artifacts::open(&artifact_root.join("")).is_err());
        fs::remove_file(&artifact_root).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&artifact_root)
            .unwrap();
        fs::set_permissions(&artifact_root, Permissions::from_mode(0o720)).unwrap();
        assert!(Artifacts::open(root.path()).is_err());
        fs::set_permissions(&artifact_root, Permissions::from_mode(0o700)).unwrap();
        let artifacts = Artifacts::open(root.path()).unwrap();
        let id = Uuid::new_v4().to_string();
        let target = other.path().join("untouched");
        fs::write(&target, b"untouched").unwrap();
        symlink(&target, artifact_root.join(format!("{id}.txt"))).unwrap();
        assert!(artifacts.path(&id, DISPLAY_NAME).is_err());
        assert!(artifacts.open_reader(&id, DISPLAY_NAME).is_err());
        assert!(artifacts.remove(&id, DISPLAY_NAME).is_err());
        symlink(&target, artifact_root.join(format!("{STAGING_PREFIX}{id}"))).unwrap();
        assert!(artifacts.remove_pending(&id).is_err());
        assert_eq!(fs::read(target).unwrap(), b"untouched");
    }

    #[test]
    fn executable_content_or_labels_are_download_only() {
        let root = private_root();
        let artifacts = Artifacts::open(root.path()).unwrap();
        let id = Uuid::new_v4().to_string();
        for bytes in [
            b"\x7fELF".as_slice(),
            b"MZ executable",
            b"\xcf\xfa\xed\xfe",
            b"#!/bin/sh\n",
            b"# launcher\n[Desktop Entry]\nType=Application\n",
        ] {
            assert!(publish(&artifacts, &id, bytes).download_only("photo.png", "image/png"));
        }
        let plain = publish(&artifacts, &id, b"ordinary contents");
        assert!(plain.download_only("App.Desktop. ", "application/octet-stream"));
        assert!(plain.download_only("report", "Application/X-Executable; charset=binary"));
        assert!(!plain.download_only("report.txt", "text/plain"));
    }
}
