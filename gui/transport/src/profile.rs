use crate::{Config, HostPin, validate_remote_bkpr_bin};
use anyhow::{Context, Result, anyhow, ensure};
use russh::keys::PublicKey;
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    fmt,
    fs::{self, File, OpenOptions, Permissions},
    io::{ErrorKind, Read, Write},
    net::SocketAddr,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
};

const MAX_PROFILE_BYTES: usize = 16 * 1024;
const MAX_ADDRESS_BYTES: usize = 128;
const MAX_USERNAME_BYTES: usize = 255;
const MAX_BINARY_BYTES: usize = 4096;
const MAX_PIN_BYTES: usize = 1024;

/// One validated SSH destination and its out-of-band Ed25519 host public key.
///
/// Treat these fields as a single snapshot. Building or persisting a profile
/// does not contact the host, enroll a key, or store SSH user credentials.
#[derive(Clone)]
pub struct HostProfile {
    fields: ProfileFields,
    pin: HostPin,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct ProfileFields {
    address: SocketAddr,
    username: String,
    binary: String,
    pin_line: String,
}

impl fmt::Debug for HostProfile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.fields, formatter)
    }
}

impl PartialEq for HostProfile {
    fn eq(&self, other: &Self) -> bool {
        self.fields == other.fields
    }
}

impl Eq for HostProfile {}

impl HostProfile {
    /// Validate a numeric IP:port, SSH account, absolute remote Bkpr path and
    /// single OpenSSH Ed25519 public key line. IPv6 addresses require brackets.
    /// Surrounding whitespace and the optional public-key comment are discarded
    /// from the pin. Invalid, missing or oversized fields return an error.
    pub fn new(address: &str, username: &str, binary: &str, pin: &str) -> Result<Self> {
        ensure!(
            address.len() <= MAX_ADDRESS_BYTES,
            "SSH address is too long"
        );
        let address = address
            .parse()
            .context("SSH address must be a numeric IP:port")?;
        validate_fields(address, username, binary)?;
        let (pin, pin_line) = parse_pin(pin)?;
        Ok(Self {
            fields: ProfileFields {
                address,
                username: username.into(),
                binary: binary.into(),
                pin_line: pin_line.into_owned(),
            },
            pin,
        })
    }

    /// Numeric SSH socket address, including its nonzero port.
    pub fn address(&self) -> SocketAddr {
        self.fields.address
    }

    /// SSH account for explicit public-key authentication.
    pub fn username(&self) -> &str {
        &self.fields.username
    }

    /// Absolute path to the Bkpr executable on the remote host.
    pub fn binary(&self) -> &str {
        &self.fields.binary
    }

    /// OpenSSH Ed25519 host public key line, without a comment or newline.
    pub fn pin_line(&self) -> &str {
        &self.fields.pin_line
    }

    /// Snapshot the SSH settings and their matching host pin for transport use.
    pub fn endpoint(&self) -> (Config, HostPin) {
        (
            Config {
                address: self.address(),
                username: self.fields.username.clone(),
                remote_bkpr_bin: self.fields.binary.clone(),
            },
            self.pin,
        )
    }

    /// Read and validate a snapshot, or return `None` if the profile is absent.
    /// Malformed, oversized and non-regular files (including links) are errors.
    /// This performs blocking I/O; call it off the UI thread.
    pub fn load(path: &Path) -> Result<Option<Self>> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("checking SSH host profile"),
        };
        ensure!(metadata.is_file(), "SSH host profile is not a regular file");
        ensure!(
            metadata.len() <= MAX_PROFILE_BYTES as u64,
            "SSH host profile is too large"
        );
        let file = match File::open(path) {
            Ok(file) => file,
            // Forget can remove the directory entry between metadata and open.
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("opening SSH host profile"),
        };
        let mut bytes = Vec::new();
        file.take(MAX_PROFILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .context("reading SSH host profile")?;
        ensure!(
            bytes.len() <= MAX_PROFILE_BYTES,
            "SSH host profile is too large"
        );
        let mut fields: ProfileFields =
            serde_json::from_slice(&bytes).context("decoding SSH host profile")?;
        validate_fields(fields.address, &fields.username, &fields.binary)?;
        let (pin, pin_line) = parse_pin(&fields.pin_line)?;
        if pin_line.as_ref() != fields.pin_line.as_str() {
            fields.pin_line = pin_line.into_owned();
        }
        Ok(Some(Self { fields, pin }))
    }

    /// Durably replace one profile in an existing app-private directory.
    ///
    /// Pass `None` for creation or the last observed contents for replacement.
    /// Mutations are serialized with a persistent adjacent lock; an unexpected
    /// or malformed current profile is never replaced. Success requires both
    /// the new file and its directory entry to be synced. If syncing fails
    /// after publication, reload before deciding whether to save again.
    /// This performs blocking I/O; call it off the UI thread.
    pub fn save(&self, path: &Path, expected: Option<&Self>) -> Result<()> {
        let (parent, lock) = ProfileLock::acquire(path)?;
        require_current(path, expected)?;
        let bytes = serde_json::to_vec(&self.fields).context("encoding SSH host profile")?;
        ensure!(
            bytes.len() <= MAX_PROFILE_BYTES,
            "SSH host profile is too large"
        );
        let nonce = getrandom::u64()
            .map_err(|error| anyhow!("obtaining temporary host profile suffix: {error}"))?;
        let temporary = parent.join(format!(".bkpr-host-profile-{nonce:016x}.tmp"));
        ensure!(
            temporary != path,
            "SSH host profile conflicts with temporary name"
        );
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .context("creating temporary SSH host profile")?;
        let publication = (|| -> Result<()> {
            file.set_permissions(Permissions::from_mode(0o600))
                .context("securing temporary SSH host profile")?;
            file.write_all(&bytes).context("writing SSH host profile")?;
            file.sync_all().context("syncing SSH host profile")?;
            fs::rename(&temporary, path).context("publishing SSH host profile")
        })();
        if let Err(error) = publication {
            let _ = fs::remove_file(temporary);
            return Err(error);
        }
        lock.sync_directory()
    }

    /// Durably remove the profile only if its validated contents match `expected`.
    /// A missing, changed or malformed profile is an error. The adjacent lock is
    /// retained for future writers. If directory sync fails after removal,
    /// reload before deciding whether to try again.
    /// This performs blocking I/O; call it off the UI thread.
    pub fn forget(path: &Path, expected: &Self) -> Result<()> {
        let (_, lock) = ProfileLock::acquire(path)?;
        require_current(path, Some(expected))?;
        fs::remove_file(path).context("removing SSH host profile")?;
        lock.sync_directory()
    }
}

fn validate_fields(address: SocketAddr, username: &str, binary: &str) -> Result<()> {
    ensure!(address.port() != 0, "SSH port must be nonzero");
    ensure!(
        !username.is_empty()
            && username.len() <= MAX_USERNAME_BYTES
            && !username
                .chars()
                .any(|ch| ch.is_control() || ch.is_whitespace()),
        "SSH username must be 1–{MAX_USERNAME_BYTES} bytes without whitespace or control characters"
    );
    ensure!(
        binary.len() <= MAX_BINARY_BYTES,
        "remote Bkpr path is too long"
    );
    validate_remote_bkpr_bin(binary)
}

fn parse_pin(input: &str) -> Result<(HostPin, Cow<'_, str>)> {
    ensure!(input.len() <= MAX_PIN_BYTES, "SSH host pin is too long");
    let input = input.trim();
    ensure!(
        !input.chars().any(char::is_control),
        "SSH host pin must be a single OpenSSH public key line"
    );
    let mut key = PublicKey::from_openssh(input).context("decoding SSH host public key")?;
    let pin = HostPin::from_key(&key)?;
    let line = if key.comment().is_empty() {
        Cow::Borrowed(input)
    } else {
        key.set_comment("");
        Cow::Owned(key.to_openssh().context("encoding SSH host public key")?)
    };
    Ok((pin, line))
}

fn require_current(path: &Path, expected: Option<&HostProfile>) -> Result<()> {
    ensure!(
        HostProfile::load(path)?.as_ref() == expected,
        "SSH host profile changed on disk; reload it before editing"
    );
    Ok(())
}

struct ProfileLock {
    file: File,
    directory: File,
}

impl ProfileLock {
    fn acquire(path: &Path) -> Result<(&Path, Self)> {
        let mut lock_name = path
            .file_name()
            .context("SSH host profile path must name a file")?
            .to_os_string();
        lock_name.push(".lock");
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let directory = File::open(parent).context("opening SSH host profile directory")?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(parent.join(lock_name))
            .context("opening SSH host profile lock")?;
        flock(&file, FlockOperation::LockExclusive).context("locking SSH host profile")?;
        Ok((parent, Self { file, directory }))
    }

    fn sync_directory(&self) -> Result<()> {
        self.directory
            .sync_all()
            .context("syncing SSH host profile directory")
    }
}

impl Drop for ProfileLock {
    fn drop(&mut self) {
        // Closing alone can leave a fork-inherited open file description locked.
        let _ = flock(&self.file, FlockOperation::Unlock);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{DirBuilderExt, symlink},
        path::PathBuf,
        sync::Barrier,
        thread,
    };

    const ADDRESS: &str = "[::1]:2200";
    const BINARY: &str = "/opt/bkpr test/bin/bkpr";
    const PIN: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILM+rvN+ot98qgEN796jTiQfZfG1KaT0PtFDJ/XFSqti";
    const OTHER_PIN: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILM+rvN+ot98qgEN796jTiQfZfG1KaT0PtFDJ/XFSqtj";
    const P256_PIN: &str = concat!(
        "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBHwf2HMM5TRXvo2SQ",
        "JjsNkiDD5KqiiNjrGVv3UUh+mMT5RHxiRtOnlqvjhQtBq0VpmpCV/PwUdhOig4vkbqAcEc="
    );

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "bkpr-host-profile-{:016x}",
                getrandom::u64().unwrap()
            ));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }

        fn profile_path(&self) -> PathBuf {
            self.0.join("host.json")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn validated_endpoint_preserves_address_account_binary_and_pin_together() {
        let profile =
            HostProfile::new(ADDRESS, "operator", BINARY, &format!("{PIN} host\r\n")).unwrap();
        let (config, pin) = profile.endpoint();
        assert_eq!(profile.address(), ADDRESS.parse::<SocketAddr>().unwrap());
        assert_eq!(profile.username(), "operator");
        assert_eq!(profile.binary(), BINARY);
        assert_eq!(profile.pin_line(), PIN);
        assert_eq!(config.address, profile.address());
        assert_eq!(config.username, profile.username());
        assert_eq!(config.remote_bkpr_bin, profile.binary());
        let expected = HostPin::from_key(&PublicKey::from_openssh(PIN).unwrap()).unwrap();
        assert_eq!(pin.0, expected.0);
    }

    #[test]
    fn rejects_invalid_host_edits() {
        let long_username = "u".repeat(MAX_USERNAME_BYTES + 1);
        let long_binary = format!("/{}", "b".repeat(MAX_BINARY_BYTES));
        let long_pin = format!("{PIN} {}", "c".repeat(MAX_PIN_BYTES));
        let multiline = format!("{PIN}\n{OTHER_PIN}");
        for (address, username, binary, pin) in [
            ("localhost:22", "operator", BINARY, PIN),
            ("127.0.0.1", "operator", BINARY, PIN),
            ("127.0.0.1:0", "operator", BINARY, PIN),
            (ADDRESS, "", BINARY, PIN),
            (ADDRESS, "user\nname", BINARY, PIN),
            (ADDRESS, &long_username, BINARY, PIN),
            (ADDRESS, "operator", "bin/bkpr", PIN),
            (ADDRESS, "operator", "/bin/bkpr\0", PIN),
            (ADDRESS, "operator", &long_binary, PIN),
            (
                ADDRESS,
                "operator",
                BINARY,
                "-----BEGIN OPENSSH PRIVATE KEY-----",
            ),
            (ADDRESS, "operator", BINARY, P256_PIN),
            (ADDRESS, "operator", BINARY, &multiline),
            (ADDRESS, "operator", BINARY, &long_pin),
        ] {
            assert!(HostProfile::new(address, username, binary, pin).is_err());
        }
    }

    #[test]
    fn only_one_concurrent_replacement_of_the_same_snapshot_succeeds() {
        let fixture = Fixture::new();
        let path = fixture.profile_path();
        let original = HostProfile::new(ADDRESS, "initial", BINARY, PIN).unwrap();
        assert_eq!(HostProfile::load(&path).unwrap(), None);
        original.save(&path, None).unwrap();
        let snapshot = HostProfile::load(&path).unwrap().unwrap();
        assert_eq!(snapshot, original);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let left = HostProfile::new("127.0.0.1:2222", "left", BINARY, OTHER_PIN).unwrap();
        let right = HostProfile::new("127.0.0.1:3333", "right", "/bin/bkpr", PIN).unwrap();
        let barrier = Barrier::new(2);
        let (a, b) = thread::scope(|scope| {
            let a = scope.spawn(|| {
                barrier.wait();
                left.save(&path, Some(&snapshot))
            });
            let b = scope.spawn(|| {
                barrier.wait();
                right.save(&path, Some(&snapshot))
            });
            (a.join().unwrap(), b.join().unwrap())
        });
        assert_ne!(a.is_ok(), b.is_ok());
        let winner = if a.is_ok() { left } else { right };
        assert!(original.save(&path, None).is_err());
        assert!(HostProfile::forget(&path, &snapshot).is_err());
        assert_eq!(HostProfile::load(&path).unwrap().as_ref(), Some(&winner));

        HostProfile::forget(&path, &winner).unwrap();
        assert_eq!(HostProfile::load(&path).unwrap(), None);
        assert!(HostProfile::forget(&path, &winner).is_err());
        assert!(winner.save(&path, Some(&winner)).is_err());
        original.save(&path, None).unwrap();
        assert_eq!(HostProfile::load(&path).unwrap(), Some(original));
    }

    #[test]
    fn malformed_or_oversized_storage_is_never_replaced_or_forgotten() {
        let fixture = Fixture::new();
        let path = fixture.profile_path();
        let profile = HostProfile::new(ADDRESS, "operator", BINARY, PIN).unwrap();
        for bad in [
            b"not JSON".to_vec(),
            format!(
                r#"{{"address":"{ADDRESS}","username":"operator","binary":"{BINARY}","pin_line":"not a key"}}"#
            )
            .into_bytes(),
            vec![b' '; MAX_PROFILE_BYTES + 1],
        ] {
            fs::write(&path, &bad).unwrap();
            assert!(HostProfile::load(&path).is_err());
            assert!(profile.save(&path, None).is_err());
            assert!(profile.save(&path, Some(&profile)).is_err());
            assert!(HostProfile::forget(&path, &profile).is_err());
            assert_eq!(fs::read(&path).unwrap(), bad);
        }
    }

    #[test]
    fn a_dangling_profile_link_is_not_treated_as_an_absent_profile() {
        let fixture = Fixture::new();
        let path = fixture.profile_path();
        let target = fixture.0.join("absent");
        symlink(&target, &path).unwrap();
        let profile = HostProfile::new(ADDRESS, "operator", BINARY, PIN).unwrap();
        assert!(HostProfile::load(&path).is_err());
        assert!(profile.save(&path, None).is_err());
        assert!(HostProfile::forget(&path, &profile).is_err());
        assert_eq!(fs::read_link(path).unwrap(), target);
    }
}
