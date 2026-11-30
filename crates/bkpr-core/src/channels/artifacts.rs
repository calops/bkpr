use std::{
    ffi::{CStr, OsStr},
    fs::{self, File, Metadata, OpenOptions, Permissions},
    io::{self, Write},
    os::fd::{AsRawFd, FromRawFd},
    os::unix::ffi::OsStrExt,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use bkpr_protocol::channels::MAX_FILE_ATTACHMENT_BYTES;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use uuid::Uuid;

const DIRECTORY: &str = "channel-artifacts";
const STAGING_PREFIX: &str = ".pending-";
const STAGING_RANDOM_BYTES: usize = 16;
const CONTENT_PREFIX_BYTES: usize = 256;
const MAX_EXTENSION_BYTES: usize = 16;
const LEAF_BUFFER_BYTES: usize = uuid::fmt::Hyphenated::LENGTH + 1 + MAX_EXTENSION_BYTES + 1;

/// Private on-disk snapshots for one session. The channel store owns their retention policy.
pub(super) struct Artifacts(Arc<Directory>);

struct Directory {
    path: PathBuf,
    file: File,
    device: u64,
    inode: u64,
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
        session
            .sync_all()
            .context("sync channel session directory")?;
        Ok(Self(Arc::new(Directory {
            path,
            file,
            device: metadata.dev(),
            inode: metadata.ino(),
        })))
    }

    /// Starts a temporary snapshot for a unique canonical UUID and a length of at most 1 GiB.
    /// Only a short ASCII alphanumeric extension from the display name is used on disk.
    pub(super) fn start(
        &self,
        id: &str,
        length: u64,
        display_name: &str,
    ) -> Result<ArtifactWriter> {
        ensure!(
            length <= MAX_FILE_ATTACHMENT_BYTES,
            "channel artifact exceeds 1 GiB"
        );
        let path = self.0.artifact_path(id, display_name)?;
        let temporary = tempfile::Builder::new()
            .prefix(STAGING_PREFIX)
            .rand_bytes(STAGING_RANDOM_BYTES)
            .permissions(Permissions::from_mode(0o600))
            .tempfile_in(&self.0.path)
            .context("create temporary channel artifact")?;
        Ok(ArtifactWriter {
            temporary: Some(temporary),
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
    pub(super) fn path(&self, id: &str, display_name: &str) -> Result<PathBuf> {
        let path = self.0.artifact_path(id, display_name)?;
        let metadata = fs::symlink_metadata(&path).context("inspect channel artifact")?;
        check_snapshot(&metadata)?;
        Ok(path)
    }

    /// Opens the same snapshot without following links and pins the checked inode for reads.
    pub(super) fn open_reader(&self, id: &str, display_name: &str) -> Result<File> {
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
        check_snapshot(&file.metadata()?)?;
        Ok(file)
    }

    /// Removes and syncs the snapshot for the original display name; absence is a no-op.
    pub(super) fn remove(&self, id: &str, display_name: &str) -> Result<()> {
        let path = self.0.artifact_path(id, display_name)?;
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                check_snapshot(&metadata)?;
                self.0.unlink(&path)?;
                self.0.sync()
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("inspect channel artifact for removal"),
        }
    }

    /// Deletes interrupted staging files and snapshots absent from committed metadata.
    /// Call once before admitting writers. Unsafe entries and lookup failures abort recovery.
    pub(super) fn recover(&self, mut keep: impl FnMut(&str) -> Result<bool>) -> Result<()> {
        self.0.check()?;
        let mut removed = false;
        for entry in fs::read_dir(&self.0.path).context("scan channel artifacts")? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_str().context("invalid channel artifact filename")?;
            let metadata = entry.metadata()?;
            if let Some(random) = name.strip_prefix(STAGING_PREFIX) {
                ensure!(
                    random.len() == STAGING_RANDOM_BYTES
                        && random.bytes().all(|byte| byte.is_ascii_alphanumeric()),
                    "invalid channel staging filename"
                );
                ensure!(
                    metadata.is_file()
                        && metadata.uid() == unsafe { libc::geteuid() }
                        && metadata.mode() & 0o7777 & !0o600 == 0
                        && (metadata.nlink() == 1 || metadata.mode() & 0o7777 == 0o400),
                    "unsafe channel staging file"
                );
            } else {
                let id = if let Some((id, extension)) = name.split_once('.') {
                    ensure!(
                        storage_extension(extension),
                        "invalid channel artifact extension"
                    );
                    id
                } else {
                    name
                };
                check_id(id)?;
                check_artifact(&metadata)?;
                if keep(id)? {
                    ensure!(metadata.nlink() == 1, "linked retained channel artifact");
                    continue;
                }
                // A crash in tempfile's no-replace fallback can leave both names for an orphan.
                // Neither name can have committed metadata until finish has checked the link count.
            }
            self.0.unlink(Path::new(name))?;
            removed = true;
        }
        if removed {
            self.0.sync()?;
        }
        Ok(())
    }
}

impl Directory {
    fn check(&self) -> Result<()> {
        check_directory(&self.path, self.device, self.inode)
    }

    fn artifact_path(&self, id: &str, display_name: &str) -> Result<PathBuf> {
        let mut leaf = [0; LEAF_BUFFER_BYTES];
        let leaf = artifact_name(id, display_name, &mut leaf)?.to_bytes();
        self.check()?;
        let mut path = PathBuf::with_capacity(self.path.as_os_str().len() + 1 + leaf.len());
        path.push(&self.path);
        path.push(OsStr::from_bytes(leaf));
        Ok(path)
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
            return Err(io::Error::last_os_error()).context("remove channel artifact file");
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

fn check_id(id: &str) -> Result<()> {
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
        buffer[start..end].copy_from_slice(extension.as_bytes());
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
        let temporary = self.temporary.context("channel artifact writer failed")?;
        ensure!(self.written == self.length, "incomplete channel artifact");
        let digest = self.sha256.finalize();
        let expected = expected_sha256.as_bytes();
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
        let published = PublishedArtifact {
            directory: self.directory,
            path: self.path,
            executable: executable_content(prefix),
            rollback: true,
        };
        let metadata = file.metadata()?;
        check_snapshot(&metadata)?;
        ensure!(
            metadata.len() == self.length,
            "channel artifact length changed"
        );
        published.directory.sync()?;
        Ok(published)
    }

    fn temporary(&mut self) -> io::Result<&mut NamedTempFile> {
        self.temporary
            .as_mut()
            .ok_or_else(|| io::Error::other("channel artifact writer failed"))
    }

    fn record_result<T>(&mut self, result: io::Result<T>) -> io::Result<T> {
        if let Err(error) = &result
            && error.kind() != io::ErrorKind::Interrupted
        {
            self.temporary = None;
        }
        result
    }
}

impl Write for ArtifactWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.length - self.written {
            self.temporary = None;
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
    executable: bool,
    rollback: bool,
}

impl PublishedArtifact {
    /// Returns the absolute path to the immutable snapshot on the owning host.
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Flags recognized executable or launcher content, extensions and MIME labels.
    pub(super) fn download_only(&self, display_name: &str, mime_type: &str) -> bool {
        if self.executable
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

    /// Disarms rollback after durable metadata registration.
    pub(super) fn retain(mut self) {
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

fn executable_content(prefix: &[u8]) -> bool {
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
        return true;
    }
    let text = prefix.strip_prefix(b"\xef\xbb\xbf").unwrap_or(prefix);
    text.starts_with(b"#!")
        || text
            .split(|&byte| byte == b'\n')
            .map(<[u8]>::trim_ascii)
            .find(|line| !line.is_empty() && !line.starts_with(b"#"))
            .is_some_and(|line| line == b"[Desktop Entry]")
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
            assert_eq!(path.file_stem().unwrap(), id.as_str());
            assert_eq!(path.extension().unwrap(), "TXT");
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o400);
            path
        };
        assert!(!path.exists());
        let published = publish(&artifacts, &id, bytes);
        published.retain();
        assert_eq!(artifacts.path(&id, DISPLAY_NAME).unwrap(), path);
        let mut reader = artifacts.open_reader(&id, DISPLAY_NAME).unwrap();
        artifacts.remove(&id, DISPLAY_NAME).unwrap();
        artifacts.remove(&id, DISPLAY_NAME).unwrap();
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
        let two = Uuid::new_v4().to_string();
        let first = publish(&artifacts, &one, b"first");
        let second = publish(&artifacts, &two, b"second");
        assert_ne!(first.path(), second.path());
        assert_eq!(fs::read(first.path()).unwrap(), b"first");
        assert_eq!(fs::read(second.path()).unwrap(), b"second");

        for name in ["bad.ext/target", "name.é", "name.verylongextension"] {
            let id = Uuid::new_v4().to_string();
            let writer = artifacts.start(&id, 0, name).unwrap();
            let snapshot = writer.finish(&digest(b"")).unwrap();
            assert_eq!(snapshot.path().file_name().unwrap(), id.as_str());
            assert_eq!(snapshot.path().parent(), first.path().parent());
        }
    }

    #[test]
    fn bad_lengths_digests_and_abandoned_writers_leave_no_files() {
        let root = private_root();
        let artifacts = Artifacts::open(root.path()).unwrap();
        let id = Uuid::new_v4().to_string();
        assert!(artifacts.start("../x", 0, DISPLAY_NAME).is_err());
        assert!(
            artifacts
                .start(&id, MAX_FILE_ATTACHMENT_BYTES + 1, DISPLAY_NAME)
                .is_err()
        );
        drop(
            artifacts
                .start(&id, MAX_FILE_ATTACHMENT_BYTES, DISPLAY_NAME)
                .unwrap(),
        );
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
                .next()
                .is_none()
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
        assert_eq!(
            fs::read_dir(root.path().join(DIRECTORY)).unwrap().count(),
            1
        );
    }

    #[test]
    fn recovery_cleans_interrupted_staging_and_unregistered_publication() {
        let root = private_root();
        let artifacts = Artifacts::open(root.path()).unwrap();
        let keep = Uuid::new_v4().to_string();
        let orphan = Uuid::new_v4().to_string();
        publish(&artifacts, &keep, b"committed").retain();
        let published = publish(&artifacts, &orphan, b"orphan");
        let alias = root
            .path()
            .join(DIRECTORY)
            .join(".pending-AAAAAAAAAAAAAAAA");
        fs::hard_link(published.path(), &alias).unwrap();
        published.retain();
        let (_, interrupted) = tempfile::Builder::new()
            .prefix(STAGING_PREFIX)
            .rand_bytes(STAGING_RANDOM_BYTES)
            .tempfile_in(root.path().join(DIRECTORY))
            .unwrap()
            .keep()
            .unwrap();
        drop(artifacts);

        let artifacts = Artifacts::open(root.path()).unwrap();
        artifacts.recover(|id| Ok(id == keep)).unwrap();
        assert!(!interrupted.exists());
        assert!(!alias.exists());
        assert!(artifacts.path(&orphan, DISPLAY_NAME).is_err());
        assert_eq!(
            fs::read(artifacts.path(&keep, DISPLAY_NAME).unwrap()).unwrap(),
            b"committed"
        );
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
        symlink(&target, artifact_root.join(format!("{id}.TXT"))).unwrap();
        assert!(artifacts.path(&id, DISPLAY_NAME).is_err());
        assert!(artifacts.open_reader(&id, DISPLAY_NAME).is_err());
        assert!(artifacts.remove(&id, DISPLAY_NAME).is_err());
        assert!(artifacts.recover(|_| Ok(false)).is_err());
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
