//! Worker-only desktop dispatch policy for authorized channel attachments.

use crate::{
    channel_files::{MAX_SOURCE_TEXT_BYTES, TransferClient},
    transport::Endpoint,
};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{
    Operation, Payload,
    channels::{
        AttachmentDescriptor, AttachmentFile, ChannelId, ChannelRequest, ChannelResponse,
        is_source_text_label,
    },
};
use pulldown_cmark::{Event, Parser, Tag};
use std::{
    env,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use tokio_util::sync::CancellationToken;

const DOWNLOAD_ONLY: &str = "This attachment type cannot be opened safely; use Download instead";
const UNSUPPORTED: &str = "Download only: unsupported type";
const TOO_LARGE: &str = "Download only: file too large for safe Open";
const RESTRICTED: &str = "Download only: restricted file";
const FILE_LOST: &str =
    "The attachment changed or is no longer readable; reopen the attachment or use Download";
const MAX_MARKDOWN_BYTES: u64 = 8 * 1024 * 1024;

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

/// Explains a metadata-only Open restriction; the worker still checks current authority and bytes.
pub(super) fn open_restriction(file: &AttachmentFile, byte_len: u32) -> Option<&'static str> {
    OpenFormat::eligible(file, u64::from(byte_len)).err()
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
            let resolved;
            let descriptor = if descriptor.file.is_some() {
                descriptor
            } else {
                resolved = resolve_legacy(endpoint, channel, descriptor, cancel)?;
                &resolved
            };
            let file = descriptor.file.as_ref().context(DOWNLOAD_ONLY)?;
            let length = u64::from(descriptor.byte_len);
            let format = OpenFormat::eligible(file, length).map_err(anyhow::Error::msg)?;
            let source_text = matches!(format, OpenFormat::SourceText);
            let opener = desktop_opener(format)?;
            let cache = cache_root();
            if endpoint.is_remote() || source_text {
                ensure!(
                    cache.is_some(),
                    "Set an absolute XDG_CACHE_HOME or HOME for the desktop attachment cache, or use Download"
                );
            }
            let path = if source_text {
                client.open_source_text_path(
                    channel,
                    descriptor,
                    cache.as_deref().expect("required for source Open"),
                    cancel,
                )
            } else {
                client.open_path(
                    channel,
                    &descriptor.id,
                    cache.as_deref().unwrap_or(Path::new("")),
                    cancel,
                )
            }?;
            let verified = VerifiedFile::open(path, format, length, cancel)?;
            dispatch(opener, &verified, endpoint, cancel)?;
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

fn resolve_legacy(
    endpoint: &Endpoint,
    channel: &ChannelId,
    expected: &AttachmentDescriptor,
    cancel: &CancellationToken,
) -> Result<AttachmentDescriptor> {
    let payload = endpoint.checked_payload(Operation::Channels {
        request: ChannelRequest::ResolveAttachment {
            channel_id: channel.clone(),
            attachment_id: expected.id.clone(),
        },
    })?;
    check_cancel(cancel)?;
    let Payload::Channels(ChannelResponse::AttachmentResolved { attachment }) = payload else {
        bail!("Unexpected attachment resolution reply; refresh the channel before opening");
    };
    ensure!(
        attachment.id == expected.id
            && attachment.byte_len == expected.byte_len
            && attachment.media_type == expected.media_type,
        "Attachment identity changed; refresh the channel before opening"
    );
    Ok(attachment)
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

#[derive(Clone, Copy)]
enum OpenFormat {
    Png,
    Jpeg,
    Gif,
    Webp,
    Bmp,
    Pdf,
    Text,
    Markdown,
    SourceText,
}

impl OpenFormat {
    fn eligible(file: &AttachmentFile, length: u64) -> Result<Self, &'static str> {
        if file.download_only {
            return Err(RESTRICTED);
        }
        let format = Self::from_label(&file.display_name, &file.mime_type).ok_or(UNSUPPORTED)?;
        let max_bytes = match format {
            Self::Markdown => MAX_MARKDOWN_BYTES,
            Self::SourceText => MAX_SOURCE_TEXT_BYTES,
            _ => u64::MAX,
        };
        if length > max_bytes {
            return Err(TOO_LARGE);
        }
        Ok(format)
    }

    fn from_label(name: &str, media_type: &str) -> Option<Self> {
        let essence = media_type
            .split_once(';')
            .map_or(media_type, |(essence, _)| essence)
            .trim();
        if is_source_text_label(name, essence) {
            return Some(Self::SourceText);
        }
        let (_, format) = [
            ("image/png", Self::Png),
            ("image/jpeg", Self::Jpeg),
            ("image/gif", Self::Gif),
            ("image/webp", Self::Webp),
            ("image/bmp", Self::Bmp),
            ("application/pdf", Self::Pdf),
            ("text/plain", Self::Text),
            ("text/markdown", Self::Markdown),
            ("text/x-markdown", Self::Markdown),
        ]
        .into_iter()
        .find(|(known, _)| essence.eq_ignore_ascii_case(known))?;
        format.matches_name(name).then_some(format)
    }

    fn matches_name(self, name: &str) -> bool {
        if name.contains(['/', '\\'])
            || name.chars().any(|c| {
                c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            })
        {
            return false;
        }
        let Some(ext) = Path::new(name).extension().and_then(|ext| ext.to_str()) else {
            return false;
        };
        let extensions: &[&str] = match self {
            Self::Png => &["png"],
            Self::Jpeg => &["jpg", "jpeg"],
            Self::Gif => &["gif"],
            Self::Webp => &["webp"],
            Self::Bmp => &["bmp"],
            Self::Pdf => &["pdf"],
            Self::Text => &["txt", "log"],
            Self::Markdown => &["md", "markdown"],
            Self::SourceText => &["txt"],
        };
        extensions
            .iter()
            .any(|known| ext.eq_ignore_ascii_case(known))
    }

    fn verify(self, file: &mut File, length: u64, cancel: &CancellationToken) -> Result<()> {
        let header_len = match self {
            Self::Text => return sniff_plain_text(file, length),
            // Only the verified private cache may supply the inert source-text copy.
            Self::SourceText => return Ok(()),
            Self::Markdown => return verify_markdown(file, length, cancel),
            Self::Png => 16,
            Self::Jpeg => 4,
            Self::Gif => 6,
            Self::Webp => 16,
            Self::Bmp => 14,
            Self::Pdf => 9,
        };
        let mut header = [0; 16];
        let header = &mut header[..header_len];
        file.read_exact(header).context(DOWNLOAD_ONLY)?;
        let valid = match self {
            Self::Png => header == b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR",
            Self::Jpeg => header.starts_with(b"\xff\xd8\xff") && (0xc0..=0xfe).contains(&header[3]),
            Self::Gif => header == b"GIF87a" || header == b"GIF89a",
            Self::Webp => {
                header.starts_with(b"RIFF")
                    && length == u64::from(u32::from_le_bytes(header[4..8].try_into()?)) + 8
                    && &header[8..12] == b"WEBP"
                    && matches!(&header[12..16], b"VP8 " | b"VP8L" | b"VP8X")
            }
            Self::Bmp => {
                header.starts_with(b"BM")
                    && length == u64::from(u32::from_le_bytes(header[2..6].try_into()?))
                    && header[6..10] == [0; 4]
            }
            Self::Pdf => {
                header.starts_with(b"%PDF-")
                    && matches!(&header[5..8], [b'1', b'.', b'0'..=b'7'] | b"2.0")
                    && matches!(header[8], b'\r' | b'\n')
            }
            Self::Text | Self::Markdown | Self::SourceText => unreachable!(),
        };
        ensure!(valid, "{DOWNLOAD_ONLY}");
        Ok(())
    }
}

struct VerifiedFile {
    path: PathBuf,
    file: File,
    snapshot: Metadata,
}

impl VerifiedFile {
    fn open(
        path: PathBuf,
        format: OpenFormat,
        length: u64,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        check_cancel(cancel)?;
        ensure!(
            path.is_absolute()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| format.matches_name(name)),
            "{DOWNLOAD_ONLY}"
        );
        let snapshot = fs::symlink_metadata(&path).context(FILE_LOST)?;
        ensure!(
            snapshot.is_file() && snapshot.len() == length,
            "{FILE_LOST}"
        );
        ensure!(snapshot.mode() & 0o7111 == 0, "{DOWNLOAD_ONLY}");
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .context(FILE_LOST)?;
        ensure!(
            same_snapshot(&snapshot, &file.metadata().context(FILE_LOST)?),
            "{FILE_LOST}"
        );
        format.verify(&mut file, length, cancel)?;
        Ok(Self {
            path,
            file,
            snapshot,
        })
    }

    fn recheck(&self) -> Result<()> {
        ensure!(
            same_snapshot(&self.snapshot, &self.file.metadata().context(FILE_LOST)?)
                && same_snapshot(
                    &self.snapshot,
                    &fs::symlink_metadata(&self.path).context(FILE_LOST)?,
                ),
            "{FILE_LOST}"
        );
        Ok(())
    }
}

fn same_snapshot(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.mode() == b.mode()
        && a.len() == b.len()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
}

fn sniff_plain_text(mut reader: impl Read, length: u64) -> Result<()> {
    let mut bytes = [0; 8192];
    let end = length.min(bytes.len() as u64) as usize;
    let partial = length > end as u64;
    let header = &mut bytes[..end];
    reader.read_exact(header).context(FILE_LOST)?;
    let text = match std::str::from_utf8(header) {
        Ok(text) => text,
        Err(error) if partial && error.error_len().is_none() => {
            std::str::from_utf8(&header[..error.valid_up_to()])?
        }
        Err(_) => bail!("{DOWNLOAD_ONLY}"),
    };
    check_passive_text(text, partial)
}

fn verify_markdown(reader: impl Read, length: u64, cancel: &CancellationToken) -> Result<()> {
    ensure!(length <= MAX_MARKDOWN_BYTES, "{TOO_LARGE}");
    let mut bytes = Vec::with_capacity(length as usize);
    reader
        .take(length)
        .read_to_end(&mut bytes)
        .context(FILE_LOST)?;
    ensure!(bytes.len() as u64 == length, "{FILE_LOST}");
    check_cancel(cancel)?;
    let text = std::str::from_utf8(&bytes).context(DOWNLOAD_ONLY)?;
    check_passive_text(text, false)?;

    // A Markdown viewer can interpret markup and links anywhere in the document.
    for (index, event) in Parser::new(text.trim_start_matches('\u{feff}')).enumerate() {
        if index.is_multiple_of(1024) {
            check_cancel(cancel)?;
        }
        let passive = match event {
            Event::Html(_) | Event::InlineHtml(_) => false,
            Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                passive_markdown_destination(&dest_url)
            }
            _ => true,
        };
        ensure!(passive, "{DOWNLOAD_ONLY}");
    }
    Ok(())
}

fn passive_markdown_destination(destination: &str) -> bool {
    let destination = destination.trim_ascii();
    if destination.bytes().any(|byte| byte.is_ascii_control()) {
        return false;
    }
    let prefix = destination
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    prefix.split_once(':').is_none_or(|(scheme, _)| {
        ["https", "http", "mailto"]
            .iter()
            .any(|known| scheme.eq_ignore_ascii_case(known))
    })
}

fn check_passive_text(text: &str, partial: bool) -> Result<()> {
    ensure!(
        text.chars()
            .all(|ch| matches!(ch, '\r' | '\n' | '\t') || !ch.is_control()),
        "{DOWNLOAD_ONLY}"
    );

    let lead = text.trim_start_matches(|ch: char| ch == '\u{feff}' || ch.is_whitespace());
    ensure!(
        !lead.starts_with('<')
            && !lead.starts_with("#!")
            && !lead.starts_with("%!")
            && !starts_ascii_case_insensitive(lead, "{\\rtf"),
        "{DOWNLOAD_ONLY}"
    );
    let first_entry = lead
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with(['#', ';']));
    if let Some(line) = first_entry {
        ensure!(
            ![
                "[Desktop Entry]",
                "[KDE Desktop Entry]",
                "[InternetShortcut]"
            ]
            .into_iter()
            .any(|group| starts_ascii_case_insensitive(line, group)),
            "{DOWNLOAD_ONLY}"
        );
    } else {
        ensure!(!partial, "{DOWNLOAD_ONLY}");
    }
    Ok(())
}

fn starts_ascii_case_insensitive(text: &str, prefix: &str) -> bool {
    text.as_bytes()
        .get(..prefix.len())
        .is_some_and(|lead| lead.eq_ignore_ascii_case(prefix.as_bytes()))
}

#[cfg(target_os = "linux")]
fn desktop_opener(format: OpenFormat) -> Result<Command> {
    ensure!(
        ["DISPLAY", "WAYLAND_DISPLAY"]
            .into_iter()
            .any(|key| env::var_os(key).is_some_and(|value| !value.is_empty())),
        "No client desktop display is available; use Download or run Bkpr from a desktop terminal"
    );
    let mut command = Command::new("gio");
    if matches!(format, OpenFormat::SourceText) {
        command.arg("launch").arg(linux_text::default_editor()?);
    } else {
        command.arg("open");
    }
    Ok(command)
}

#[cfg(target_os = "macos")]
fn desktop_opener(format: OpenFormat) -> Result<Command> {
    let mut command = Command::new("/usr/bin/open");
    if matches!(format, OpenFormat::SourceText) {
        command.arg("-t");
    }
    Ok(command)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn desktop_opener(_format: OpenFormat) -> Result<Command> {
    bail!("Desktop Open is unavailable on this client platform; use Download")
}

fn dispatch(
    mut command: Command,
    file: &VerifiedFile,
    endpoint: &Endpoint,
    cancel: &CancellationToken,
) -> Result<()> {
    file.recheck()?;
    check_cancel(cancel)?;
    endpoint
        .ensure_live()
        .context("Attachment access was lost before opening; refresh the channel")?;
    command
        .arg(&file.path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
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
    use std::os::unix::fs::{PermissionsExt, symlink};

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

    fn source_fixture(name: &str, media: &str) -> AttachmentFile {
        AttachmentFile {
            session_id: "fixture".into(),
            host_path: PathBuf::from("/private/snapshot"),
            display_name: name.into(),
            mime_type: media.into(),
            sha256: "0".repeat(64),
            download_only: false,
        }
    }

    #[test]
    fn only_matching_external_formats_offer_open() {
        for (name, media) in [
            ("notes.TXT", "text/plain"),
            ("notes.txt", " Text/Plain ; charset=utf-8"),
            ("scan.JPEG", "image/jpeg"),
            ("document.pdf", "application/pdf"),
            ("spec.MD", "text/markdown; charset=utf-8"),
            ("long.Markdown", "text/x-markdown"),
            ("report.PY", "text/plain"),
            ("setup.py", "text/x-python"),
            ("helper.sh", "application/x-sh"),
            ("native.rs", "text/x-rust"),
            (
                "README.md",
                crate::channel_files::mime_from_name("README.md"),
            ),
        ] {
            assert_eq!(
                open_restriction(&source_fixture(name, media), 1),
                None,
                "{name}"
            );
        }
        for (name, media) in [
            ("job.desktop", "text/plain"),
            ("job.desktop", "application/x-desktop"),
            ("setup.command", "text/plain"),
            ("site.html", "text/html"),
            ("art.svg", "image/svg+xml"),
            ("book.pdf", "application/octet-stream"),
            ("book.txt", "application/pdf"),
            ("double.md.html", "text/markdown"),
            ("page.md", "text/html"),
            ("unknown.md", "application/octet-stream"),
            ("notes.txt", "text/markdown"),
            ("script.py.desktop", "text/x-python"),
            ("script\u{202e}.py", "text/x-python"),
            ("icon.py", "image/png"),
            ("unknown.py", "application/octet-stream"),
            ("run.sh", "text/x-python"),
            ("../other.png", "image/png"),
            ("misleading\u{202e}.png", "image/png"),
        ] {
            assert_eq!(
                open_restriction(&source_fixture(name, media), 1),
                Some(UNSUPPORTED),
                "{name}"
            );
        }
        assert_eq!(
            open_restriction(
                &source_fixture("large.md", "text/markdown"),
                MAX_MARKDOWN_BYTES as u32
            ),
            None
        );
        assert_eq!(
            open_restriction(
                &source_fixture("large.md", "text/markdown"),
                MAX_MARKDOWN_BYTES as u32 + 1
            ),
            Some(TOO_LARGE)
        );
    }

    #[test]
    fn source_text_does_not_override_explicit_restrictions_or_offer_originals() {
        let mut file = source_fixture("tool.py", "text/x-python");
        let format = OpenFormat::eligible(&file, 128).unwrap();
        assert!(format.matches_name("digest.txt"));
        assert!(!format.matches_name("script.py"));
        assert_eq!(
            open_restriction(&file, MAX_SOURCE_TEXT_BYTES as u32 + 1),
            Some(TOO_LARGE)
        );
        file.download_only = true;
        assert_eq!(open_restriction(&file, 128), Some(RESTRICTED));
    }

    #[test]
    fn text_sniff_reads_only_the_prefix_and_allows_prose_with_examples() {
        let mut bytes = vec![b'a'; 8191];
        bytes.extend_from_slice("é\n夜".as_bytes());
        sniff_plain_text(&bytes[..8192], bytes.len() as u64).unwrap();
        let notes = "Notes:\n<element> example\n#! example\n東京".as_bytes();
        sniff_plain_text(notes, notes.len() as u64).unwrap();

        for header in [
            b"\xef\xbb\xbf#!/bin/sh\nexit\n".as_slice(),
            b"\n# launcher comment\n[Desktop Entry]\nName=Not notes",
            b"\n\t<!doctype html>",
            b"{\\rtf1 embedded}",
            b"notes\xc3",
            b"notes\0binary",
        ] {
            assert!(sniff_plain_text(header, header.len() as u64).is_err());
        }
    }

    #[test]
    fn markdown_open_accepts_passive_content_and_checks_the_whole_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("report.md");
        let cancel = CancellationToken::new();
        let format = OpenFormat::from_label("Report.MD", "text/markdown").unwrap();
        let verify = |contents: &[u8]| {
            fs::write(&path, contents).unwrap();
            VerifiedFile::open(path.clone(), format, contents.len() as u64, &cancel)
        };

        let notes = "\u{feff}# Meeting notes\n\n\
            [Project](https://example.org) · [Plan](other.md#plan) · 東京\n\n\
            ```html\n<script>example()</script>\n```\n";
        verify(notes.as_bytes()).unwrap().recheck().unwrap();
        for disguised in [
            b"<!DOCTYPE html>\n<title>Not Markdown</title>".as_slice(),
            b"#!/bin/sh\nexit\n",
            b"\n# Launcher comment\n[Desktop Entry]\nType=Application\n",
        ] {
            assert!(verify(disguised).is_err());
        }
        let mut long = b"# Meeting notes\n\n".to_vec();
        long.extend_from_slice(&[b'x'; 8192]);
        let unmodified = long.len();
        for tail in [
            b"\n\n<script>example()</script>".as_slice(),
            b"\n\nText with <button onclick=\"example()\">markup</button>.",
            b"\n\n[Link](jav&#97;script&#58;example())",
            b"\n\n[Link][ref]\n\n[ref]: javascript:example()",
            b"\n\n![Image](data:image/example,bytes)",
            b"\n\ntrailing NUL\0",
            b"\n\ninvalid UTF-8\xc3",
        ] {
            long.extend_from_slice(tail);
            assert!(verify(&long).is_err(), "{tail:?}");
            long.truncate(unmodified);
        }

        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(verify(notes.as_bytes()).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let misleading_path = root.path().join("report.html");
        fs::write(&misleading_path, notes).unwrap();
        assert!(VerifiedFile::open(misleading_path, format, notes.len() as u64, &cancel).is_err());
    }

    #[test]
    fn verified_path_rejects_disguise_symlink_executable_and_replacement() {
        let root = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let path = root.path().join("report.pdf");
        let pdf = b"%PDF-1.7\n";
        fs::write(&path, b"\x7fELF code").unwrap();
        assert!(
            VerifiedFile::open(path.clone(), OpenFormat::Pdf, pdf.len() as u64, &cancel).is_err()
        );
        fs::write(&path, pdf).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            VerifiedFile::open(path.clone(), OpenFormat::Pdf, pdf.len() as u64, &cancel).is_err()
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let symlink_path = root.path().join("another.pdf");
        symlink(&path, &symlink_path).unwrap();
        assert!(
            VerifiedFile::open(symlink_path, OpenFormat::Pdf, pdf.len() as u64, &cancel).is_err()
        );
        let original =
            VerifiedFile::open(path.clone(), OpenFormat::Pdf, pdf.len() as u64, &cancel).unwrap();
        original.recheck().unwrap();
        fs::rename(&path, root.path().join("prior.pdf")).unwrap();
        fs::write(&path, pdf).unwrap();
        assert!(original.recheck().is_err());
    }
}
