//! Worker-only desktop dispatch policy for authorized channel attachments.

use crate::{
    channel_files::{OpenTarget, TransferClient},
    transport::{self, Endpoint},
};
use anyhow::{Context, Result, ensure};
use bkpr_protocol::channels::{AttachmentDescriptor, ChannelId};
use std::{
    env, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const DISPATCH_TIMEOUT: Duration = Duration::from_secs(30);
const REAP_TIMEOUT: Duration = Duration::from_secs(2);

/// An explicit local user action. Overwrite may only be set after destination confirmation.
pub(super) enum Action {
    /// Dispatch the verified snapshot to the client desktop's default handler.
    Open,
    /// Publish a copy at the exact client-local destination.
    Download {
        /// Exact client-local destination selected in the download form.
        path: PathBuf,
        /// Whether the user explicitly confirmed replacement.
        overwrite: bool,
        /// A missing conventional Downloads directory may be created on this worker.
        create_base: Option<&'static Path>,
    },
}

/// Outcome of one explicit desktop action. Open dispatch is not viewer presentation.
#[derive(Debug)]
pub(super) enum Receipt {
    /// The client OS opener reported successful dispatch.
    OpenDispatched,
    /// A complete file was published at the selected destination.
    DownloadedPath(PathBuf),
    /// No data was published; the destination already exists and needs explicit consent.
    DestinationExists(PathBuf),
}

/// Run one action on the original endpoint, only on a worker. Never retry either action.
pub(super) fn run(
    endpoint: &Endpoint,
    channel: &ChannelId,
    descriptor: &AttachmentDescriptor,
    action: Action,
    cancel: &CancellationToken,
) -> Result<Receipt> {
    check_cancel(cancel)?;
    let client = TransferClient::User(endpoint);
    match action {
        Action::Download {
            path,
            overwrite,
            create_base,
        } => {
            if let Some(base) = create_base {
                crate::download_paths::create_default(base)?;
            }
            let result = client.download(channel, &descriptor.id, &path, overwrite, cancel);
            finish_download(result, path, overwrite)
        }
        Action::Open => {
            #[cfg(target_os = "linux")]
            ensure!(
                ["DISPLAY", "WAYLAND_DISPLAY"]
                    .into_iter()
                    .any(|key| env::var_os(key).is_some_and(|value| !value.is_empty())),
                "No client desktop display is available; save a copy or run Bkpr from a desktop terminal"
            );
            let cache = cache_root().map(|path| path.join("attachments"));
            let target = client.open_path(channel, descriptor, cache.as_deref(), cancel)?;
            let opener = desktop_opener(target.plain_text())?;
            dispatch(opener, &target, endpoint, cancel)?;
            Ok(Receipt::OpenDispatched)
        }
    }
}

fn finish_download(
    result: Result<AttachmentDescriptor>,
    path: PathBuf,
    overwrite: bool,
) -> Result<Receipt> {
    match result {
        Ok(_) => Ok(Receipt::DownloadedPath(path)),
        Err(error)
            if !overwrite
                && error.chain().any(|cause| {
                    cause
                        .downcast_ref::<io::Error>()
                        .is_some_and(|error| error.kind() == io::ErrorKind::AlreadyExists)
                }) =>
        {
            Ok(Receipt::DestinationExists(path))
        }
        Err(error) => Err(error),
    }
}

/// Bkpr's own directory for data that can be deleted at any time.
pub(super) fn cache_root() -> Option<PathBuf> {
    env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| path.join(".cache"))
        })
        .map(|path| path.join("bkpr"))
}

fn check_cancel(cancel: &CancellationToken) -> Result<()> {
    ensure!(!cancel.is_cancelled(), "Attachment action cancelled");
    Ok(())
}

#[cfg(target_os = "linux")]
fn desktop_opener(plain_text: bool) -> Result<Command> {
    let mut command = Command::new("gio");
    if plain_text {
        command.arg("launch").arg(linux_text::default_editor()?);
    } else {
        command.arg("open");
    }
    Ok(command)
}

#[cfg(target_os = "macos")]
fn desktop_opener(plain_text: bool) -> Result<Command> {
    let mut command = Command::new("/usr/bin/open");
    if plain_text {
        command.arg("-t");
    }
    Ok(command)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn desktop_opener(_plain_text: bool) -> Result<Command> {
    anyhow::bail!("Desktop Open is unavailable on this client platform; save a copy instead")
}

fn dispatch(
    mut command: Command,
    target: &OpenTarget,
    endpoint: &Endpoint,
    cancel: &CancellationToken,
) -> Result<()> {
    check_cancel(cancel)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("creating the desktop opener runtime")?;
    command
        .arg(target.path().context(
            "The attachment changed or is no longer readable; reopen the attachment or save a copy",
        )?)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    endpoint
        .ensure_live()
        .context("Attachment access was lost before opening; refresh the channel")?;
    runtime.block_on(launch(command, cancel))
}

async fn launch(command: Command, cancel: &CancellationToken) -> Result<()> {
    let mut command = tokio::process::Command::from(command);
    command.kill_on_drop(true);
    check_cancel(cancel)?;
    let mut child = command.spawn().map_err(|error| {
        let advice = if cfg!(target_os = "linux") && error.kind() == io::ErrorKind::NotFound {
            "gio is missing; install the GLib CLI on the client or save a copy"
        } else {
            "Could not run the client desktop opener; check the desktop session or save a copy"
        };
        anyhow::Error::new(error).context(advice)
    })?;
    let status = wait_for_dispatch(
        &mut child,
        cancel,
        tokio::time::Instant::now() + DISPATCH_TIMEOUT,
    )
    .await?;
    ensure!(
        status.success(),
        "The desktop did not accept Open; check the desktop session and default app for this file type, or save a copy ({status})"
    );
    Ok(())
}

async fn wait_for_dispatch(
    child: &mut tokio::process::Child,
    cancel: &CancellationToken,
    deadline: tokio::time::Instant,
) -> Result<std::process::ExitStatus> {
    let reason = tokio::select! {
        biased;
        _ = cancel.cancelled() => "Open was cancelled after the desktop launcher started",
        status = child.wait() => {
            return status
                .context("Could not confirm the desktop launcher's result")
                .map_err(transport::mark_outcome_unknown);
        }
        _ = tokio::time::sleep_until(deadline) => "The desktop launcher did not confirm Open before the deadline",
    };
    let error = anyhow::anyhow!("{reason}; it may already have handed off the file");
    // Kill and reap only our child, not its process group or any viewer.
    let error = match tokio::time::timeout(REAP_TIMEOUT, child.kill()).await {
        Ok(Ok(())) => error,
        Ok(Err(kill)) => error.context(format!("Could not reap the desktop launcher: {kill}")),
        Err(_) => error.context("Timed out reaping the desktop launcher"),
    };
    Err(transport::mark_outcome_unknown(error))
}

#[cfg(target_os = "linux")]
mod linux_text {
    use anyhow::{Context, Result, ensure};
    use gio::prelude::Cast;
    use std::path::PathBuf;

    pub(super) fn default_editor() -> Result<PathBuf> {
        // Ask GIO for the user's text association, not the file's detected MIME
        // type or a generic file URI handler.
        let editor = gio::AppInfo::default_for_type("text/plain", false).context(
            "No client desktop handler is registered for plain text; save a copy instead",
        )?;
        desktop_file(editor)
    }

    /// Only a desktop entry has a file that `gio launch` accepts. GIO may return
    /// another kind of handler.
    pub(super) fn desktop_file(editor: gio::AppInfo) -> Result<PathBuf> {
        let path = editor
            .downcast::<gio_unix::DesktopAppInfo>()
            .ok()
            .and_then(|editor| editor.filename())
            .context("The default plain-text handler has no desktop file; save a copy instead")?;
        ensure!(
            path.is_absolute(),
            "The default plain-text handler has no absolute desktop file"
        );
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run the ignored fixture with a private desktop database, never the user's.
    #[cfg(target_os = "linux")]
    fn editor_lookup(root: &Path, associate: bool) -> std::process::Output {
        let applications = root.join("share/applications");
        std::fs::create_dir_all(&applications).unwrap();
        std::fs::create_dir_all(root.join("config")).unwrap();
        if associate {
            for name in ["alpha", "chosen", "zulu"] {
                std::fs::write(
                    applications.join(format!("{name}.desktop")),
                    format!(
                        "[Desktop Entry]\nType=Application\nName={name}\nExec=/bin/sh %f\nMimeType=text/plain;\n"
                    ),
                )
                .unwrap();
            }
            std::fs::write(
                root.join("config/mimeapps.list"),
                "[Default Applications]\ntext/plain=chosen.desktop\n",
            )
            .unwrap();
        }
        Command::new(env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "attachment_desktop::tests::editor_lookup_fixture",
                "--nocapture",
            ])
            .env_clear()
            .env("HOME", root)
            .env("XDG_DATA_HOME", root.join("share"))
            .env("XDG_DATA_DIRS", root.join("none"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_CONFIG_DIRS", root.join("none"))
            .output()
            .unwrap()
    }

    #[test]
    #[ignore = "needs the private desktop database of editor_lookup"]
    #[cfg(target_os = "linux")]
    fn editor_lookup_fixture() {
        match linux_text::default_editor() {
            Ok(path) => println!("editor={}", path.display()),
            Err(error) => println!("error={error}"),
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn plain_text_opens_with_the_associated_editor() {
        let root = tempfile::tempdir().unwrap();
        let output = editor_lookup(root.path(), true);
        let expected = root.path().join("share/applications/chosen.desktop");
        let output = String::from_utf8(output.stdout).unwrap();
        assert!(
            output.contains(&format!("editor={}\n", expected.display())),
            "{output}"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn an_editor_without_a_desktop_file_is_refused() {
        let command =
            gio::AppInfo::create_from_commandline("/bin/sh", None, gio::AppInfoCreateFlags::NONE)
                .unwrap();
        assert_eq!(
            linux_text::desktop_file(command).unwrap_err().to_string(),
            "The default plain-text handler has no desktop file; save a copy instead"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn plain_text_without_an_association_suggests_a_copy() {
        let root = tempfile::tempdir().unwrap();
        let output = String::from_utf8(editor_lookup(root.path(), false).stdout).unwrap();
        assert!(
            output.contains("error=No client desktop handler is registered for plain text; save a copy instead\n"),
            "{output}"
        );
    }

    #[tokio::test]
    async fn cancellation_before_spawn_does_not_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("dispatched");
        let mut command = Command::new("touch");
        command.arg(&marker);
        let cancel = CancellationToken::new();
        cancel.cancel();

        let error = launch(command, &cancel).await.unwrap_err();
        assert_eq!(error.to_string(), "Attachment action cancelled");
        assert!(!transport::outcome_unknown(&error));
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn cancellation_or_expiry_reaps_the_launcher_and_leaves_dispatch_unknown() {
        use std::{future::Future, os::fd::OwnedFd, os::unix::process::ExitStatusExt, task::Poll};

        for expired in [false, true] {
            // The open writer keeps our launcher blocked, without a sleep or a process group.
            let (reader, _writer) = std::os::unix::net::UnixStream::pair().unwrap();
            let mut child = tokio::process::Command::new("cat")
                .stdin(Stdio::from(OwnedFd::from(reader)))
                .stdout(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let cancel = CancellationToken::new();
            let now = tokio::time::Instant::now();
            let deadline = if expired { now } else { now + DISPATCH_TIMEOUT };
            let error = {
                let dispatch = wait_for_dispatch(&mut child, &cancel, deadline);
                tokio::pin!(dispatch);
                if !expired {
                    std::future::poll_fn(|cx| {
                        assert!(dispatch.as_mut().poll(cx).is_pending());
                        Poll::Ready(())
                    })
                    .await;
                    cancel.cancel();
                }
                dispatch.await.unwrap_err()
            };
            assert!(transport::outcome_unknown(&error));
            let status = child.try_wait().unwrap().expect("launcher was reaped");
            assert_eq!(status.signal(), Some(libc::SIGKILL));
        }
    }

    #[tokio::test]
    async fn cancelling_the_launcher_does_not_cancel_its_viewer() {
        use std::{io::Write, os::fd::OwnedFd, os::unix::process::CommandExt};
        use tokio::io::AsyncReadExt;

        let (reader, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut launcher = Command::new("/bin/sh");
        launcher
            .args(["-c", "exec 3<&0; cat <&3 & wait"])
            .process_group(0)
            .stdin(Stdio::from(OwnedFd::from(reader)))
            .stdout(Stdio::piped());
        let mut child = tokio::process::Command::from(launcher)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut viewer = child.stdout.take().unwrap();
        let mut echo = [0];
        writer.write_all(b"1").unwrap();
        viewer.read_exact(&mut echo).await.unwrap();
        assert_eq!(&echo, b"1");

        let cancel = CancellationToken::new();
        cancel.cancel();
        let deadline = tokio::time::Instant::now() + DISPATCH_TIMEOUT;
        let error = wait_for_dispatch(&mut child, &cancel, deadline)
            .await
            .unwrap_err();
        assert!(transport::outcome_unknown(&error));

        writer.write_all(b"2").unwrap();
        viewer.read_exact(&mut echo).await.unwrap();
        assert_eq!(&echo, b"2");
        drop(writer);
        assert_eq!(viewer.read(&mut echo).await.unwrap(), 0);
    }

    #[test]
    fn only_unconfirmed_destination_collision_requests_replacement() {
        let path = PathBuf::from("/tmp/target.txt");
        let publication_error =
            |kind| Err(anyhow::Error::new(io::Error::from(kind)).context("publishing download"));
        assert!(matches!(
            finish_download(
                publication_error(io::ErrorKind::AlreadyExists),
                path.clone(),
                false,
            )
            .unwrap(),
            Receipt::DestinationExists(original) if original == path
        ));
        assert!(
            finish_download(
                publication_error(io::ErrorKind::AlreadyExists),
                path.clone(),
                true,
            )
            .is_err()
        );
        assert!(
            finish_download(
                publication_error(io::ErrorKind::PermissionDenied),
                path,
                false,
            )
            .is_err()
        );
    }
}
