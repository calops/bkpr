//! Saved SSH remotes: the transport's `HostProfiles` store plus remotes fixed on the command line.
//!
//! Saving never contacts the host. A remote may be saved without a host key; the first
//! connection then shows the probed fingerprint for an explicit trust decision, which pins it
//! and enables the remote in one durable step (`HostProfiles::trust_and_enable`). Connection and
//! attached-session switches are durable per device-key fingerprint. Store operations block, so
//! the worker runs them off the UI thread.

use anyhow::{Context, Result, bail};
use bkpr_foreground_transport::{HostProfile, HostProfiles, SavedProfile};
use std::path::Path;

/// One remote the client can connect to.
#[derive(Clone, Debug, PartialEq)]
pub struct HostEntry {
    /// Stable identity: the saved profile ID, or `cli` for a command-line endpoint.
    pub id: String,
    /// The exact validated endpoint; its pin is empty until the host key is trusted.
    pub profile: HostProfile,
    /// The saved snapshot every durable change is checked against; `None` when not persisted.
    pub saved: Option<SavedProfile>,
}

impl HostEntry {
    /// A non-persisted remote, for example given with `--config/--pin`.
    pub fn fixed(profile: HostProfile) -> Self {
        Self {
            id: "cli".into(),
            profile,
            saved: None,
        }
    }

    /// The address as Slint shows it: `host` or `host:port`, port 22 omitted.
    pub fn address(&self) -> String {
        self.profile.address().to_string()
    }

    /// The host of the SSH address, without its port.
    pub fn host_name(&self) -> String {
        self.profile.address().host().to_string()
    }

    /// `user@address`, used for endpoint captions.
    pub fn label(&self) -> String {
        format!("{}@{}", self.profile.username(), self.address())
    }

    /// Whether the host key is pinned.
    pub fn verified(&self) -> bool {
        !self.profile.pin_line().is_empty()
    }

    /// Durable preferences for the device key `credential`: (connect switch, attached sessions).
    pub fn preferences(&self, credential: &str) -> (bool, Vec<String>) {
        self.saved
            .as_ref()
            .and_then(|saved| saved.preferences(credential))
            .map_or((false, Vec::new()), |preferences| {
                (preferences.enabled(), preferences.sessions().to_vec())
            })
    }
}

/// Read every saved remote after `fixed` ones. A missing store is empty.
pub fn load(store: Option<&Path>, fixed: &[HostEntry]) -> Result<Vec<HostEntry>> {
    let mut hosts = fixed.to_vec();
    if let Some(path) = store {
        let profiles = HostProfiles::load(path)?;
        hosts.extend(profiles.entries().iter().map(|saved| HostEntry {
            id: saved.id().to_owned(),
            profile: saved.profile().clone(),
            saved: Some(saved.clone()),
        }));
    }
    Ok(hosts)
}

/// A durable change to the saved remotes.
#[derive(Clone, Debug)]
pub enum Change {
    /// Add a new remote, pinned or not.
    Add(HostProfile),
    /// Replace exactly this saved remote's endpoint and pin; clears its preferences.
    Replace(SavedProfile, HostProfile),
    /// Remove exactly this saved remote.
    Remove(SavedProfile),
    /// Pin the trusted host key and turn the remote on for the credential, atomically.
    Trust {
        /// The unpinned snapshot the user verified.
        saved: SavedProfile,
        /// The canonical OpenSSH host key line the user accepted.
        pin_line: String,
        /// Device-key fingerprint.
        credential: String,
    },
    /// Turn the remote's connection switch on or off for the credential.
    Enable {
        /// The snapshot the switch belongs to.
        saved: SavedProfile,
        /// Device-key fingerprint.
        credential: String,
        /// The new switch value.
        enabled: bool,
    },
    /// Attach or detach one session on Home for the credential.
    Session {
        /// The snapshot the switch belongs to.
        saved: SavedProfile,
        /// Device-key fingerprint.
        credential: String,
        /// Persistent session ID.
        session: String,
        /// Whether the session appears on Home.
        enabled: bool,
    },
    /// Clear every remote's preferences, before deleting the device key.
    ClearPreferences,
}

/// Apply `change` to the store at `path`, returning the ID it created, if any.
pub fn apply(path: &Path, change: Change) -> Result<Option<String>> {
    match change {
        Change::Add(profile) => {
            let before = HostProfiles::load(path)?;
            let after = HostProfiles::add(path, profile)?;
            after
                .entries()
                .iter()
                .find(|saved| before.entry(saved.id()).is_none())
                .map(|saved| Some(saved.id().to_owned()))
                .context("saved remote not found after adding it")
        }
        Change::Replace(saved, profile) => {
            HostProfiles::replace(path, &saved, profile).map(|_| None)
        }
        Change::Remove(saved) => HostProfiles::remove(path, &saved).map(|_| None),
        Change::Trust {
            saved,
            pin_line,
            credential,
        } => HostProfiles::trust_and_enable(path, &saved, &pin_line, &credential).map(|_| None),
        Change::Enable {
            saved,
            credential,
            enabled,
        } => HostProfiles::set_enabled(path, &saved, &credential, enabled).map(|_| None),
        Change::Session {
            saved,
            credential,
            session,
            enabled,
        } => HostProfiles::set_session(path, &saved, &credential, &session, enabled).map(|_| None),
        Change::ClearPreferences => HostProfiles::clear_preferences(path).map(|_| None),
    }
}

/// Refuse a change that needs a host store.
pub fn unavailable() -> Result<Option<String>> {
    bail!("remotes cannot be saved here")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpinned_remotes_save_and_trust_pins_and_enables_them() {
        let dir = std::env::temp_dir().join(format!("bkpr-rune-hosts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hosts.json");
        let _ = std::fs::remove_file(&path);
        let profile = HostProfile::new("tower.example.org:2222", "me", "", "").unwrap();
        let id = apply(&path, Change::Add(profile)).unwrap().unwrap();
        let saved = load(Some(&path), &[]).unwrap().remove(0);
        assert_eq!(saved.id, id);
        assert!(!saved.verified());
        assert_eq!(saved.address(), "tower.example.org:2222");
        let pin =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";
        apply(
            &path,
            Change::Trust {
                saved: saved.saved.clone().unwrap(),
                pin_line: pin.into(),
                credential: "SHA256:JjpNvkFIj7hyFLADIznbufDI2hTBbfzxMIS/PCVS7KU".into(),
            },
        )
        .unwrap();
        let trusted = load(Some(&path), &[]).unwrap().remove(0);
        assert!(trusted.verified());
        assert_eq!(
            trusted.preferences("SHA256:JjpNvkFIj7hyFLADIznbufDI2hTBbfzxMIS/PCVS7KU"),
            (true, Vec::new())
        );
        assert_eq!(
            trusted.preferences("SHA256:2SmKENGwc1g33EvYXaxkGw887yekfl1TpU8vP1svz/o"),
            (false, Vec::new())
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
