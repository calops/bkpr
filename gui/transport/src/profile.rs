use crate::{Config, HostPin, validate_remote_bkpr_bin};
use anyhow::{Context, Result, anyhow, ensure};
use russh::keys::PublicKey;
use rustix::{
    fs::{FlockOperation, Mode, OFlags, flock, open},
    io::Errno,
};
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    borrow::Cow,
    fmt,
    fs::{self, File, OpenOptions, Permissions},
    io::{Read, Write},
    net::SocketAddr,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
};

const MAX_LEGACY_BYTES: usize = 16 * 1024;
const MAX_STORE_BYTES: usize = 256 * 1024;
const MAX_PROFILES: usize = 16;
const STORE_VERSION: u32 = 1;
const LEGACY_ID: &str = "legacy";
const MAX_ADDRESS_BYTES: usize = 128;
const MAX_USERNAME_BYTES: usize = 255;
const MAX_BINARY_BYTES: usize = 4096;
const MAX_PIN_BYTES: usize = 1024;

/// One validated SSH destination and its out-of-band Ed25519 host public key.
///
/// Treat these fields as a single snapshot. Building or persisting a profile
/// does not contact the host, enroll a key, or store SSH user credentials.
#[derive(Clone, Serialize)]
#[serde(transparent)]
pub struct HostProfile {
    fields: ProfileFields,
    #[serde(skip)]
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

impl<'de> Deserialize<'de> for HostProfile {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut fields = ProfileFields::deserialize(deserializer)?;
        validate_fields(fields.address, &fields.username, &fields.binary)
            .map_err(serde::de::Error::custom)?;
        let (pin, pin_line) = parse_pin(&fields.pin_line).map_err(serde::de::Error::custom)?;
        if pin_line.as_ref() != fields.pin_line {
            fields.pin_line = pin_line.into_owned();
        }
        Ok(Self { fields, pin })
    }
}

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
    pub fn endpoint(self) -> (Config, HostPin) {
        (
            Config {
                address: self.address(),
                username: self.fields.username,
                remote_bkpr_bin: self.fields.binary,
            },
            self.pin,
        )
    }

    /// Read exactly one saved snapshot for direct (non-chooser) mode.
    /// An absent or empty store returns `None`; multiple profiles are ambiguous.
    /// Malformed, oversized and non-regular files (including links) are errors.
    /// This performs blocking I/O.
    pub fn load(path: &Path) -> Result<Option<Self>> {
        let mut profiles = HostProfiles::load(path)?.profiles;
        ensure!(
            profiles.len() <= 1,
            "Direct pane mode requires exactly one saved SSH host; use Manage sessions to choose a remote"
        );
        Ok(profiles.pop().map(|saved| saved.profile))
    }
}

/// A saved remote's stable ID and exact persisted revision.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SavedProfile {
    id: String,
    revision: u64,
    profile: HostProfile,
}

impl SavedProfile {
    /// Stable identity used to route a remote's foreground visit.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The validated endpoint and pinned host key at this revision.
    pub fn profile(&self) -> &HostProfile {
        &self.profile
    }

    /// Convert this snapshot to its paired SSH settings and pinned host key.
    pub fn endpoint(self) -> (Config, HostPin) {
        self.profile.endpoint()
    }
}

/// The bounded saved remote catalog in an app-private file.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostProfiles {
    version: u32,
    profiles: Vec<SavedProfile>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    Versioned(HostProfiles),
    Legacy(HostProfile),
}

impl HostProfiles {
    /// Read and validate all entries. A legacy single profile is projected as
    /// one stable entry without modifying the file. Performs blocking I/O.
    pub fn load(path: &Path) -> Result<Self> {
        let file = match open(
            path,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(file) => File::from(file),
            Err(Errno::NOENT) => return Ok(Self::with_profiles(Vec::new())),
            Err(error) => return Err(error).context("opening saved SSH hosts"),
        };
        let metadata = file.metadata().context("checking saved SSH hosts")?;
        ensure!(metadata.is_file(), "Saved SSH hosts are not a regular file");
        ensure!(
            metadata.len() <= MAX_STORE_BYTES as u64,
            "Saved SSH host file is too large"
        );
        let mut bytes = Vec::new();
        file.take(MAX_STORE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .context("reading saved SSH hosts")?;
        ensure!(
            bytes.len() <= MAX_STORE_BYTES,
            "Saved SSH host file is too large"
        );
        match serde_json::from_slice(&bytes).context("decoding saved SSH hosts")? {
            Stored::Legacy(profile) => {
                ensure!(
                    bytes.len() <= MAX_LEGACY_BYTES,
                    "Legacy SSH host file is too large"
                );
                Ok(Self::with_profiles(vec![SavedProfile {
                    id: LEGACY_ID.into(),
                    revision: 0,
                    profile,
                }]))
            }
            Stored::Versioned(store) => {
                ensure!(
                    store.version == STORE_VERSION,
                    "Unsupported SSH host file version"
                );
                ensure!(
                    store.profiles.len() <= MAX_PROFILES,
                    "Too many saved SSH hosts"
                );
                for (index, entry) in store.profiles.iter().enumerate() {
                    ensure!(
                        entry.id == LEGACY_ID
                            || entry.id.len() == 32
                                && entry
                                    .id
                                    .bytes()
                                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
                        "Invalid saved SSH host ID"
                    );
                    ensure!(
                        store.profiles[..index]
                            .iter()
                            .all(|previous| previous.id != entry.id),
                        "Duplicate saved SSH host ID"
                    );
                }
                Ok(store)
            }
        }
    }

    /// Entries in saved order.
    pub fn entries(&self) -> &[SavedProfile] {
        &self.profiles
    }

    /// Resolve exactly one immutable entry by stable ID.
    pub fn entry(&self, id: &str) -> Option<&SavedProfile> {
        self.profiles.iter().find(|saved| saved.id == id)
    }

    /// Durably append a new entry without replacing any existing profile.
    /// Returns the published catalog. Performs blocking I/O in a private directory.
    pub fn add(path: &Path, profile: HostProfile) -> Result<Self> {
        Self::update(path, |current| {
            ensure!(
                current.profiles.len() < MAX_PROFILES,
                "Too many saved SSH hosts"
            );
            let mut random = [0; 16];
            getrandom::fill(&mut random)
                .map_err(|error| anyhow!("obtaining saved SSH host ID: {error}"))?;
            let id = format!("{:032x}", u128::from_ne_bytes(random));
            ensure!(
                current.entry(&id).is_none(),
                "Saved SSH host ID already exists"
            );
            current.profiles.push(SavedProfile {
                id,
                revision: 0,
                profile,
            });
            Ok(())
        })
    }

    /// Durably replace the exact expected entry, preserving its stable ID.
    /// Unrelated entry changes do not conflict. Returns the published catalog.
    /// This performs blocking I/O; after any error, reread before retrying.
    pub fn replace(path: &Path, expected: &SavedProfile, profile: HostProfile) -> Result<Self> {
        Self::update(path, |current| {
            let index = current.require_current(expected)?;
            let entry = &mut current.profiles[index];
            entry.revision = entry
                .revision
                .checked_add(1)
                .context("SSH host revision exhausted")?;
            entry.profile = profile;
            Ok(())
        })
    }

    /// Durably remove only the exact expected entry, without touching credentials.
    /// Returns the published catalog. Performs blocking I/O; reread after errors.
    pub fn remove(path: &Path, expected: &SavedProfile) -> Result<Self> {
        Self::update(path, |current| {
            let index = current.require_current(expected)?;
            current.profiles.remove(index);
            Ok(())
        })
    }

    fn with_profiles(profiles: Vec<SavedProfile>) -> Self {
        Self {
            version: STORE_VERSION,
            profiles,
        }
    }

    fn require_current(&self, expected: &SavedProfile) -> Result<usize> {
        self.profiles
            .iter()
            .position(|saved| saved == expected)
            .context("Saved SSH host changed on disk; review it before editing")
    }

    fn update(path: &Path, mutate: impl FnOnce(&mut Self) -> Result<()>) -> Result<Self> {
        let (parent, lock) = ProfileLock::acquire(path)?;
        let mut current = Self::load(path)?;
        mutate(&mut current)?;
        let bytes = serde_json::to_vec(&current).context("encoding saved SSH hosts")?;
        ensure!(
            bytes.len() <= MAX_STORE_BYTES,
            "Saved SSH host file is too large"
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
        lock.sync_directory()?;
        Ok(current)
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
        let file = File::from(
            open(
                parent.join(lock_name),
                OFlags::RDWR
                    | OFlags::CREATE
                    | OFlags::CLOEXEC
                    | OFlags::NOFOLLOW
                    | OFlags::NONBLOCK,
                Mode::RUSR | Mode::WUSR,
            )
            .context("opening SSH host profile lock")?,
        );
        ensure!(
            file.metadata()
                .context("checking SSH host profile lock")?
                .is_file(),
            "SSH host profile lock is not a regular file"
        );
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
        assert_eq!(profile.address(), ADDRESS.parse::<SocketAddr>().unwrap());
        assert_eq!(profile.username(), "operator");
        assert_eq!(profile.binary(), BINARY);
        assert_eq!(profile.pin_line(), PIN);
        let (config, pin) = profile.endpoint();
        assert_eq!(config.address, ADDRESS.parse::<SocketAddr>().unwrap());
        assert_eq!(config.username, "operator");
        assert_eq!(config.remote_bkpr_bin, BINARY);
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
        let saved = HostProfiles::add(&path, original.clone()).unwrap();
        let snapshot = &saved.entries()[0];
        assert_eq!(HostProfile::load(&path).unwrap().as_ref(), Some(&original));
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
                HostProfiles::replace(&path, snapshot, left.clone())
            });
            let b = scope.spawn(|| {
                barrier.wait();
                HostProfiles::replace(&path, snapshot, right.clone())
            });
            (a.join().unwrap(), b.join().unwrap())
        });
        assert_ne!(a.is_ok(), b.is_ok());
        let winner = if a.is_ok() { left } else { right };
        assert!(HostProfiles::remove(&path, snapshot).is_err());
        assert_eq!(HostProfile::load(&path).unwrap().as_ref(), Some(&winner));

        let current = HostProfiles::load(&path).unwrap();
        let current = current.entry(snapshot.id()).unwrap();
        HostProfiles::remove(&path, current).unwrap();
        assert_eq!(HostProfile::load(&path).unwrap(), None);
        assert!(HostProfiles::remove(&path, current).is_err());
        assert!(HostProfiles::replace(&path, current, winner).is_err());
        let added = HostProfiles::add(&path, original.clone()).unwrap();
        assert_ne!(added.entries()[0].id(), current.id());
        assert_eq!(HostProfile::load(&path).unwrap(), Some(original));
    }

    #[test]
    fn legacy_entry_migrates_in_place_and_independent_changes_preserve_each_other() {
        let fixture = Fixture::new();
        let path = fixture.profile_path();
        let legacy = HostProfile::new(ADDRESS, "legacy-user", BINARY, PIN).unwrap();
        let legacy_bytes = serde_json::to_vec(&legacy.fields).unwrap();
        fs::write(&path, &legacy_bytes).unwrap();
        let initial = HostProfiles::load(&path).unwrap();
        let first = &initial.entries()[0];
        assert_eq!(first.profile(), &legacy);
        assert_eq!(HostProfile::load(&path).unwrap().as_ref(), Some(&legacy));
        assert_eq!(fs::read(&path).unwrap(), legacy_bytes);

        let other = HostProfile::new("127.0.0.1:2222", "other", BINARY, OTHER_PIN).unwrap();
        let with_other = HostProfiles::add(&path, other.clone()).unwrap();
        let second = &with_other.entries()[1];
        assert_eq!(with_other.entry(first.id()), Some(first));
        assert_ne!(first.id(), second.id());
        assert_eq!(second.profile(), &other);
        assert!(HostProfile::load(&path).is_err());

        let first_edit = HostProfile::new(ADDRESS, "legacy-edit", BINARY, PIN).unwrap();
        let second_edit =
            HostProfile::new("127.0.0.1:3333", "other-edit", BINARY, OTHER_PIN).unwrap();
        let barrier = Barrier::new(2);
        thread::scope(|scope| {
            let a = scope.spawn(|| {
                barrier.wait();
                HostProfiles::replace(&path, first, first_edit.clone()).unwrap();
            });
            let b = scope.spawn(|| {
                barrier.wait();
                HostProfiles::replace(&path, second, second_edit.clone()).unwrap();
            });
            a.join().unwrap();
            b.join().unwrap();
        });
        let current = HostProfiles::load(&path).unwrap();
        let first_current = current.entry(first.id()).unwrap();
        let second_current = current.entry(second.id()).unwrap();
        assert_eq!(first_current.profile(), &first_edit);
        assert_eq!(second_current.profile(), &second_edit);
        let remaining = HostProfiles::remove(&path, first_current).unwrap();
        assert_eq!(remaining.entries(), std::slice::from_ref(second_current));
        assert_eq!(HostProfile::load(&path).unwrap(), Some(second_edit));
    }

    #[test]
    fn stale_removal_cannot_delete_a_profile_changed_back_to_its_old_values() {
        let fixture = Fixture::new();
        let path = fixture.profile_path();
        let profile = HostProfile::new(ADDRESS, "operator", BINARY, PIN).unwrap();
        let original = HostProfiles::add(&path, profile.clone()).unwrap();
        let stale = &original.entries()[0];
        let edit = HostProfile::new(ADDRESS, "edited", BINARY, OTHER_PIN).unwrap();
        let edited = HostProfiles::replace(&path, stale, edit).unwrap();
        let restored = HostProfiles::replace(&path, &edited.entries()[0], profile).unwrap();
        let current = &restored.entries()[0];
        assert_eq!(current.id(), stale.id());
        assert_eq!(current.profile(), stale.profile());
        assert!(HostProfiles::remove(&path, stale).is_err());
        assert_eq!(
            HostProfiles::load(&path).unwrap().entry(current.id()),
            Some(current)
        );
    }

    #[test]
    fn a_full_catalog_rejects_an_add_without_changing_existing_entries() {
        let fixture = Fixture::new();
        let path = fixture.profile_path();
        let profile = HostProfile::new(ADDRESS, "operator", BINARY, PIN).unwrap();
        for _ in 0..MAX_PROFILES {
            HostProfiles::add(&path, profile.clone()).unwrap();
        }
        let full = fs::read(&path).unwrap();
        assert!(HostProfiles::add(&path, profile).is_err());
        assert_eq!(fs::read(&path).unwrap(), full);
        assert_eq!(
            HostProfiles::load(&path).unwrap().entries().len(),
            MAX_PROFILES
        );
    }

    #[test]
    fn malformed_or_oversized_storage_is_never_replaced_or_forgotten() {
        let fixture = Fixture::new();
        let path = fixture.profile_path();
        let profile = HostProfile::new(ADDRESS, "operator", BINARY, PIN).unwrap();
        let stored = HostProfiles::add(&path, profile.clone()).unwrap();
        let saved = &stored.entries()[0];
        for bad in [
            b"not JSON".to_vec(),
            format!(
                r#"{{"address":"{ADDRESS}","username":"operator","binary":"{BINARY}","pin_line":"not a key"}}"#
            )
            .into_bytes(),
            br#"{"version":2,"profiles":[]}"#.to_vec(),
            serde_json::to_vec(&serde_json::json!({
                "version": STORE_VERSION,
                "profiles": [saved, saved],
            }))
            .unwrap(),
            vec![b' '; MAX_STORE_BYTES + 1],
        ] {
            fs::write(&path, &bad).unwrap();
            assert!(HostProfile::load(&path).is_err());
            assert!(HostProfiles::add(&path, profile.clone()).is_err());
            assert!(HostProfiles::replace(&path, saved, profile.clone()).is_err());
            assert!(HostProfiles::remove(&path, saved).is_err());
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
        assert!(HostProfiles::add(&path, profile).is_err());
        assert_eq!(fs::read_link(path).unwrap(), target);
    }
}
