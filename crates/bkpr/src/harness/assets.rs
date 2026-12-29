//! Private, launch-lifetime assets and shared MCP credential bootstrap.
use super::{Capture, validate_text};
use anyhow::{Context, Result, ensure};
use bkpr_protocol::{CaptureGrant, HarnessKind};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions, Permissions},
    io::{Read, Write},
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::AtomicBool,
};

const MAX_CREDENTIAL_BYTES: u64 = 64 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials<Grant = CaptureGrant, DataPath = PathBuf> {
    grant: Grant,
    program: DataPath,
    socket: DataPath,
    /// Whether Pi's launcher told its agent about widgets. Presentation only, never authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    widgets: Option<bool>,
}

/// Create an owner-only temporary directory for launch-local assets.
pub(super) fn private_directory(prefix: &str) -> Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix(prefix)
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .context("create private launch-local harness directory")
}

/// Create a new launch-local asset readable and writable only by its owner.
pub(super) fn write_private(path: &Path, contents: &[u8]) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .context("create launch-local harness asset")?
        .write_all(contents)
        .context("write launch-local harness asset")
}

/// Store the launch grant and callback paths in a private credential file.
pub(super) fn write_credentials(capture: &Capture, path: &Path) -> Result<()> {
    write_launch(capture, None, path)
}

/// Store credentials with the widget answer of Pi's launcher, so this launch's MCP repeats it.
pub(super) fn write_launch(capture: &Capture, widgets: Option<bool>, path: &Path) -> Result<()> {
    let credentials = Credentials {
        grant: &capture.grant,
        program: capture.program.as_path(),
        socket: capture.socket.as_path(),
        widgets,
    };
    write_private(path, &serde_json::to_vec(&credentials)?)
}

pub(super) fn read_credentials(path: &Path, kind: HarnessKind) -> Result<Capture> {
    Ok(read_launch(path, kind)?.0)
}

fn read_launch(path: &Path, kind: HarnessKind) -> Result<(Capture, Option<bool>)> {
    ensure!(
        path.is_absolute(),
        "capture credential path must be absolute"
    );
    let parent = fs::symlink_metadata(
        path.parent()
            .context("capture credentials have no parent")?,
    )?;
    ensure!(
        parent.is_dir()
            && parent.uid() == rustix::process::geteuid().as_raw()
            && parent.permissions().mode() & 0o777 == 0o700,
        "capture credential directory must be private and owned (0700)"
    );
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .context("open launch-local capture credentials")?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == rustix::process::geteuid().as_raw()
            && metadata.permissions().mode() & 0o777 == 0o600
            && metadata.nlink() == 1
            && metadata.len() <= MAX_CREDENTIAL_BYTES,
        "capture credentials must be a bounded private owned regular file (0600)"
    );
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_CREDENTIAL_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_CREDENTIAL_BYTES,
        "capture credentials exceed limit"
    );
    let credentials: Credentials = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("invalid launch-local capture credentials"))?;
    ensure!(
        credentials.grant.kind == kind && kind.is_managed(),
        "capture credential harness mismatch"
    );
    validate_text(&credentials.grant.launch_id, 512, "capture launch ID")?;
    validate_text(&credentials.grant.token, 512, "capture capability")?;
    validate_text(&credentials.grant.pane_id, 512, "capture pane ID")?;
    ensure!(
        credentials.program.is_absolute() && credentials.socket.is_absolute(),
        "capture paths must be absolute"
    );
    ensure!(
        credentials.widgets.is_none() || kind == HarnessKind::Pi,
        "only a Pi launch stores a widget answer"
    );
    let capture = Capture {
        grant: credentials.grant,
        program: credentials.program,
        socket: credentials.socket,
        revoke_on_drop: false,
        ended: AtomicBool::new(false),
    };
    Ok((capture, credentials.widgets))
}

/// Replace this process with the shared MCP using private launch credentials.
pub(super) fn exec_mcp(path: &Path, kind: HarnessKind) -> Result<i32> {
    let (capture, widgets) = read_launch(path, kind)?;
    let mut command =
        Command::new(std::env::current_exe().context("locate shared MCP executable")?);
    capture.apply(&mut command);
    if kind == HarnessKind::Agy {
        for name in [
            "ANTIGRAVITY_LS_ADDRESS",
            "ANTIGRAVITY_CSRF_TOKEN",
            "ANTIGRAVITY_CONVERSATION_ID",
        ] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
    }
    command.args(["capture", "mcp", "--harness", kind.as_str()]);
    // An argument, unlike an environment variable, isn't passed on to other launches.
    if let Some(widgets) = widgets {
        command.args(["--widgets", if widgets { "true" } else { "false" }]);
    }
    Err(command.exec()).context("execute launch-authenticated shared MCP")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn credential_files_reject_exposed_permissions_and_aliases() {
        let directory = private_directory("bkpr-private-assets-").unwrap();
        assert_eq!(
            fs::metadata(directory.path()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let path = directory.path().join("credentials");
        let contents = serde_json::json!({
            "grant": {
                "launch_id": "fixture-launch",
                "token": "t".repeat(64),
                "pane_id": "fixture-pane",
                "kind": "opencode"
            },
            "program": "/fixture/bkpr",
            "socket": "/fixture/socket"
        });
        write_private(&path, &serde_json::to_vec(&contents).unwrap()).unwrap();
        let (capture, widgets) = read_launch(&path, HarnessKind::Opencode).unwrap();
        assert_eq!(widgets, None);
        // Nothing answers on that socket, so this launch mustn't claim widgets.
        assert!(!super::super::agent::widgets_offered(&capture));
        let foreign = directory.path().join("foreign");
        write_launch(&capture, Some(true), &foreign).unwrap();
        assert!(read_launch(&foreign, HarnessKind::Opencode).is_err());
        let mut pi = contents.clone();
        pi["grant"]["kind"] = "pi".into();
        let source = directory.path().join("pi");
        write_private(&source, &serde_json::to_vec(&pi).unwrap()).unwrap();
        let (capture, _) = read_launch(&source, HarnessKind::Pi).unwrap();
        for told in [None, Some(false), Some(true)] {
            let launch = directory.path().join(format!("launch-{told:?}"));
            write_launch(&capture, told, &launch).unwrap();
            assert_eq!(read_launch(&launch, HarnessKind::Pi).unwrap().1, told);
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_credentials(&path, HarnessKind::Opencode).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let alias = directory.path().join("alias");
        fs::hard_link(&path, &alias).unwrap();
        assert!(read_credentials(&path, HarnessKind::Opencode).is_err());
        fs::remove_file(alias).unwrap();
        let link = directory.path().join("symlink");
        symlink(&path, &link).unwrap();
        assert!(read_credentials(&link, HarnessKind::Opencode).is_err());
    }

    #[test]
    fn credential_decode_errors_never_include_values() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("credentials");
        write_private(&path, br#"{"grant":{"kind":"private-secret-value"}}"#).unwrap();
        let error = read_credentials(&path, HarnessKind::Opencode)
            .err()
            .unwrap();
        assert!(!format!("{error:#}").contains("private-secret-value"));
    }
}
