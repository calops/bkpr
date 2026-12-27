//! Logical session identity, daemon startup defaults and attached-client authority.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

/// Session name selected when the caller supplies no explicit name.
pub const DEFAULT_SESSION_NAME: &str = "bkpr";

/// Host lease file, relative to the host state root; held exclusively by the live host.
pub const HOST_LEASE_FILE: &str = "host.lock";

/// Pending `bkpr daemon restart` intent, relative to the host state root.
///
/// Only the restart command reads it. A host started without the matching
/// restart flag discards it after acquiring the host lease, so an ordinary cold
/// start never revives an interrupted restart's session set.
pub const RESTART_INTENT_FILE: &str = "restart-intent.json";

/// Validate an exact UTF-8 session name without interpreting it as a path.
///
/// Returns an error for an empty name or any control character.
pub fn valid_session_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty() && !name.chars().any(char::is_control),
        "session name must be nonempty and contain no control characters"
    );
    Ok(())
}

/// Derive a path-safe storage key for an exact valid logical session name.
///
/// Returns an error if the name is empty or contains control characters.
pub fn session_key(name: &str) -> Result<String> {
    use sha2::{Digest, Sha256};
    valid_session_name(name)?;
    Ok(format!("{:x}", Sha256::digest(name.as_bytes())))
}

/// Live identity of the host daemon, independent of its sessions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonInfo {
    /// Fresh host-process incarnation, never restored from storage.
    pub daemon_id: String,
    /// Current operating-system process ID; not an authentication credential.
    pub pid: u32,
}

/// One open session and its session-scoped native endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEndpoint {
    /// Persistent identity and current runtime instance.
    pub session: SessionInfo,
    /// Private Unix socket serving only this session.
    #[serde(with = "crate::path_wire")]
    pub socket: std::path::PathBuf,
}

/// Persistent session identity qualified by its live host and session instances.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// Exact user-visible session name, not a filesystem path component.
    pub name: String,
    /// Persistent logical identity; independent of any daemon process.
    pub session_id: String,
    /// Host-process incarnation shared by its sessions, never restored from storage.
    pub daemon_id: String,
    /// Fresh session runtime instance, including reopen within the same daemon.
    pub session_instance_id: String,
}

/// Immutable session startup policy for new panes; never client-local state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnDefaults {
    /// Default program and arguments used when a new pane supplies no command.
    pub argv: Vec<String>,
    /// Default absolute launch directory, preserving native path bytes.
    #[serde(with = "crate::path_wire")]
    pub cwd: std::path::PathBuf,
    /// Absolute HOME directory used for newly spawned pane processes.
    #[serde(with = "crate::path_wire")]
    pub home: std::path::PathBuf,
    /// Clear inherited environment and use the isolated launch environment.
    pub isolated_environment: bool,
    /// Owning-side command interpreter, independent of the default pane program.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::path_wire::optional"
    )]
    pub shell: Option<std::path::PathBuf>,
}

/// Secret authority for one attached client; debug output redacts the token.
#[derive(Clone, Serialize, Deserialize)]
pub struct ClientAuthority {
    /// Opaque identity assigned to the attached client.
    pub client_id: String,
    /// Secret used to authenticate client-scoped operations.
    pub token: String,
}
impl std::fmt::Debug for ClientAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientAuthority")
            .field("client_id", &self.client_id)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

/// Session attachment lifecycle notification on its client's event stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientEvent {
    /// Lifecycle or role invalidation discriminator. Use [`Self::role_event`] for role events.
    pub event: String,
    /// Detach explanation, or decimal role revision for a role invalidation.
    pub reason: String,
}

impl ClientEvent {
    /// Construct a role invalidation on the registered lifetime stream.
    pub fn roles_changed(event: crate::roles::RoleEvent) -> Self {
        Self {
            event: match event.kind {
                crate::roles::RoleEventKind::Roster => "roles_changed",
                crate::roles::RoleEventKind::Approvals => "role_approvals_changed",
            }
            .into(),
            reason: event.revision.to_string(),
        }
    }

    /// Decode a role invalidation; returns `None` for other lifetime events.
    pub fn role_event(&self) -> Result<Option<crate::roles::RoleEvent>> {
        let kind = match self.event.as_str() {
            "roles_changed" => crate::roles::RoleEventKind::Roster,
            "role_approvals_changed" => crate::roles::RoleEventKind::Approvals,
            _ => return Ok(None),
        };
        let revision = self.reason.parse()?;
        ensure!(revision != 0, "zero role event revision");
        Ok(Some(crate::roles::RoleEvent { revision, kind }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_exact_and_not_path_sanitized() {
        for name in ["bkpr", " ", "../other", ".", "..", "a/b", "日本語 🐈"] {
            valid_session_name(name).unwrap();
        }
        for name in ["", "x\n", "\0", "\u{7f}"] {
            assert!(valid_session_name(name).is_err());
        }
    }

    #[test]
    fn credentials_are_redacted_even_in_nested_operation_debug() {
        let authority = ClientAuthority {
            client_id: "client".into(),
            token: "secret-token".into(),
        };
        assert!(!format!("{authority:?}").contains("secret-token"));
        let request = crate::Request::new(crate::Operation::Client {
            authority,
            request: Box::new(crate::Operation::ClientActivate {
                detach_others: true,
                agent_socket: Some("/private/source-agent.sock".into()),
                widgets: false,
            }),
        });
        assert!(!format!("{request:?}").contains("secret-token"));
        assert!(!format!("{request:?}").contains("/private/source-agent.sock"));
    }

    #[test]
    fn activation_preserves_explicit_absence_without_an_ambient_default() {
        let request = crate::Request::new(crate::Operation::ClientActivate {
            detach_others: false,
            agent_socket: None,
            widgets: false,
        });
        let value = serde_json::to_value(request).unwrap();
        assert!(value["agent_socket"].is_null());
        let decoded: crate::Request = serde_json::from_value(value).unwrap();
        assert!(matches!(
            decoded.operation,
            crate::Operation::ClientActivate {
                agent_socket: None,
                ..
            }
        ));
        assert!(
            serde_json::from_value::<crate::Request>(serde_json::json!({
                "version": crate::PROTOCOL_VERSION,
                "op": "client_activate",
                "detach_others": false,
            }))
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn activation_source_preserves_raw_unix_bytes_and_stays_out_of_debug() {
        use std::os::unix::ffi::OsStringExt;
        let path = std::path::PathBuf::from(std::ffi::OsString::from_vec(
            b"/private/source-\xff.sock".to_vec(),
        ));
        let request = crate::Request::new(crate::Operation::ClientActivate {
            detach_others: false,
            agent_socket: Some(path.clone()),
            widgets: false,
        });
        let value = serde_json::to_value(&request).unwrap();
        assert!(value["agent_socket"]["unix_bytes"].is_array());
        let decoded: crate::Request = serde_json::from_value(value).unwrap();
        let crate::Operation::ClientActivate { agent_socket, .. } = decoded.operation else {
            panic!("expected activation");
        };
        assert_eq!(agent_socket, Some(path));
        let debug = format!("{request:?}");
        assert!(!debug.contains("source-"));
        assert!(!debug.contains("unix_bytes"));
    }
}
