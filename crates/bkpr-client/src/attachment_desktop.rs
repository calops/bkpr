//! Worker-only desktop dispatch policy for authorized channel attachments.

use crate::{
    channel_files::{OpenTarget, TransferClient},
    transport::Endpoint,
};
use anyhow::{Context, Result, ensure};
use bkpr_protocol::channels::{AttachmentDescriptor, ChannelId};
use std::{
    env, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use tokio_util::sync::CancellationToken;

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
                "No client desktop display is available; use Download or run Bkpr from a desktop terminal"
            );
            let cache = cache_root();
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

fn cache_root() -> Option<PathBuf> {
    env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| path.join(".cache"))
        })
        .map(|path| path.join("bkpr/attachments"))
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
    anyhow::bail!("Desktop Open is unavailable on this client platform; use Download")
}

fn dispatch(
    mut command: Command,
    target: &OpenTarget,
    endpoint: &Endpoint,
    cancel: &CancellationToken,
) -> Result<()> {
    command
        .arg(target.path().context(
            "The attachment changed or is no longer readable; reopen the attachment or use Download",
        )?)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    check_cancel(cancel)?;
    endpoint
        .ensure_live()
        .context("Attachment access was lost before opening; refresh the channel")?;
    let status = command.status().map_err(|error| {
        let advice = if cfg!(target_os = "linux") && error.kind() == io::ErrorKind::NotFound {
            "gio is missing; install the GLib CLI on the client or use Download"
        } else {
            "Could not run the client desktop opener; check the desktop session or use Download"
        };
        anyhow::Error::new(error).context(advice)
    })?;
    ensure!(
        status.success(),
        "The desktop did not accept Open; check the desktop session and default app for this file type, or use Download ({status})"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
mod linux_text {
    use anyhow::{Context, Result, ensure};
    use std::{
        ffi::{CStr, OsStr, c_char, c_int, c_void},
        os::unix::ffi::OsStrExt,
        path::PathBuf,
        ptr::NonNull,
    };

    #[link(name = "gio-2.0")]
    unsafe extern "C" {
        fn g_app_info_get_default_for_type(content_type: *const c_char, uris: c_int)
        -> *mut c_void;
        fn g_desktop_app_info_get_filename(app: *mut c_void) -> *const c_char;
    }

    #[link(name = "gobject-2.0")]
    unsafe extern "C" {
        fn g_object_unref(object: *mut c_void);
    }

    pub(super) fn default_editor() -> Result<PathBuf> {
        // Ask GIO for the user's text association, not the file's detected MIME
        // type or a generic file URI handler. The filename is owned by the app info.
        let editor = unsafe { g_app_info_get_default_for_type(c"text/plain".as_ptr(), 0) };
        let editor = NonNull::new(editor)
            .context("No client desktop handler is registered for plain text; use Download")?;
        let path = unsafe {
            let filename = g_desktop_app_info_get_filename(editor.as_ptr());
            let path = (!filename.is_null())
                .then(|| PathBuf::from(OsStr::from_bytes(CStr::from_ptr(filename).to_bytes())));
            g_object_unref(editor.as_ptr());
            path
        };
        let path =
            path.context("The default plain-text handler has no desktop file; use Download")?;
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
