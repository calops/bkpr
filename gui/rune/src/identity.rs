//! The device's SSH user identity, behind one interface for every platform.
//!
//! Android keeps a non-exportable P-256 key in AndroidKeyStore (`bkpr-android-host`); the
//! desktop host uses an explicit Ed25519 key file. Every method may block (keystore JNI or file
//! I/O), so the worker calls them off the UI thread.

use anyhow::{Context, Result, bail};
use bkpr_foreground_transport::UserIdentity;
use russh::keys::HashAlg;
use std::path::PathBuf;

/// Public description of the device identity. Never contains private key material.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeviceKey {
    /// OpenSSH SHA-256 fingerprint, such as `SHA256:…`.
    pub fingerprint: String,
    /// OpenSSH `authorized_keys` line to enroll on a host, when known.
    pub public_line: Option<String>,
}

/// A failure reading or creating the device's SSH identity.
pub enum KeyError {
    /// Android preserved an export because it could not confirm whether the identity exists.
    UnconfirmedAbsence(String),
    /// Another failure that can be retried without deleting the identity.
    Unavailable(String),
}

impl KeyError {
    pub(crate) fn from_load(error: &anyhow::Error) -> Self {
        let message = format!("{error:#}");
        #[cfg(target_os = "android")]
        if error.is::<bkpr_android_host::UnconfirmedKeyAbsence>() {
            return Self::UnconfirmedAbsence(message);
        }
        Self::Unavailable(message)
    }
}

/// A source of the device's SSH user identity.
pub trait Identities: Send + Sync {
    /// Read the existing identity without creating or changing it.
    fn load(&self) -> Result<Option<DeviceKey>>;
    /// Create a new identity. Refuses to replace an existing one.
    fn create(&self) -> Result<DeviceKey>;
    /// Whether [`Identities::create`] is supported here.
    fn can_create(&self) -> bool;
    /// A transport identity bound to the exact key with `fingerprint`; fails if it changed.
    fn identity(&self, fingerprint: &str) -> Result<UserIdentity>;
    /// Permanently delete the identity. Errors where the platform does not own the key.
    fn forget(&self) -> Result<()>;
}

/// An explicit, unencrypted Ed25519 OpenSSH private key file (desktop only).
pub struct FileIdentity(pub PathBuf);

impl Identities for FileIdentity {
    fn load(&self) -> Result<Option<DeviceKey>> {
        let key = russh::keys::load_secret_key(&self.0, None).context("reading identity file")?;
        let public = key.public_key();
        Ok(Some(DeviceKey {
            fingerprint: public.fingerprint(HashAlg::Sha256).to_string(),
            public_line: Some(public.to_openssh().context("encoding public key")?),
        }))
    }

    fn create(&self) -> Result<DeviceKey> {
        bail!("this host uses the --identity file; it does not create keys")
    }

    fn can_create(&self) -> bool {
        false
    }

    fn identity(&self, fingerprint: &str) -> Result<UserIdentity> {
        Ok(UserIdentity::ed25519_file_pinned(
            self.0.clone(),
            fingerprint.to_owned(),
        ))
    }

    fn forget(&self) -> Result<()> {
        bail!("this host uses the --identity file; delete that file yourself")
    }
}

/// No identity is configured (desktop demo without `--identity`).
pub struct NoIdentity;

impl Identities for NoIdentity {
    fn load(&self) -> Result<Option<DeviceKey>> {
        Ok(None)
    }

    fn create(&self) -> Result<DeviceKey> {
        bail!("pass --identity to use an SSH key on this host")
    }

    fn can_create(&self) -> bool {
        false
    }

    fn identity(&self, _: &str) -> Result<UserIdentity> {
        bail!("no SSH identity is configured")
    }

    fn forget(&self) -> Result<()> {
        bail!("no SSH identity is configured")
    }
}
