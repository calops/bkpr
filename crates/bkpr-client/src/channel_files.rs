//! Worker-only file transfers, verified downloads and local Open paths.

mod local;
pub use local::{Source, SourceStamp};

use crate::transport::{self, Endpoint};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{Operation, Payload, bulk, channels::*};
use std::{
    io::{self, Read, Seek, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::Path,
};
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;

/// An authorized, digest-verified file held open until the caller hands it to the desktop.
#[derive(Debug)]
pub struct OpenTarget {
    source: Source,
    plain_text: bool,
}

impl OpenTarget {
    /// Recheck that the pathname and held descriptor still identify the verified file.
    /// Call immediately before dispatch; an external viewer reopens the path independently.
    pub fn path(&self) -> Result<&Path> {
        self.source.verified_path()
    }

    /// Whether this target must use the native plain-text editor association.
    pub(crate) fn plain_text(&self) -> bool {
        self.plain_text
    }
}

/// Media type of a PsychoScript widget source file, given to `.psychoscript` names.
pub const WIDGET_MIME: &str = "text/x-psychoscript";

/// Guess an advisory MIME type from the display basename, never from file contents.
/// Unknown extensions use `application/octet-stream`.
pub fn mime_from_name(name: &str) -> &'static str {
    if python_source_extension(trimmed_extension(name)) {
        "text/x-python"
    } else if trimmed_extension(name).eq_ignore_ascii_case("psychoscript") {
        WIDGET_MIME
    } else {
        mime_guess::from_path(name)
            .first_raw()
            .unwrap_or("application/octet-stream")
    }
}

fn trimmed_extension(name: &str) -> &str {
    name.trim_end_matches([' ', '.'])
        .rsplit_once('.')
        .map_or("", |(_, ext)| ext)
}

fn python_source_extension(ext: &str) -> bool {
    ["py", "pyw", "pyi"]
        .iter()
        .any(|value| ext.eq_ignore_ascii_case(value))
}

fn is_python_label(name: &str, media_type: &str) -> bool {
    let ext = trimmed_extension(name);
    python_source_extension(ext)
        || ["pyc", "pyo", "pyz", "pyzw"]
            .iter()
            .any(|value| ext.eq_ignore_ascii_case(value))
        || [
            "text/x-python",
            "application/x-python",
            "text/python",
            "application/python",
            "application/x-python-code",
            "application/x-python-bytecode",
            "application/x-python-archive",
        ]
        .iter()
        .any(|value| media_type.eq_ignore_ascii_case(value))
}

/// Presentation metadata to snapshot with the selected file.
pub struct UploadMetadata<'a> {
    /// Display basename, not a path for the daemon to open.
    pub display_name: &'a str,
    /// Advisory MIME type, without parameters.
    pub media_type: &'a str,
    /// Optional accessible description.
    pub alt_text: Option<&'a str>,
}

/// One original channel authority. No transfer operation reconnects or retries.
pub enum TransferClient<'a> {
    /// Registered local or SSH application attachment.
    User(&'a Endpoint),
    /// Launch-local authenticated channel operations on the owning host.
    Agent {
        /// Private session socket supplied by the launch.
        socket: &'a Path,
        /// Wrap the channel request in the current guarded native agent operation.
        wrap: &'a dyn Fn(ChannelRequest) -> Operation,
    },
    /// Launch-local caller without a bearer credential. Its trusted relay admits only the requested operation.
    Relay {
        /// Return the one-operation connection and its decoded first reply; never return credentials.
        /// Own the exchange's deadlines and capture the same token passed to the transfer call.
        /// Use [`with_cancellable_stream`] for blocking I/O once connected.
        connect: &'a dyn Fn(ChannelRequest) -> Result<(UnixStream, Payload)>,
    },
}

impl TransferClient<'_> {
    fn cancellation<'a>(&'a self, user: &'a CancellationToken) -> TransferCancellation<'a> {
        TransferCancellation {
            user,
            lease: match self {
                Self::User(endpoint) => Some(endpoint.file_cancellation()),
                _ => None,
            },
        }
    }

    fn request<T>(
        &self,
        request: ChannelRequest,
        cancel: &TransferCancellation<'_>,
        run: impl FnOnce(FileStream<'_>, Payload) -> Result<T>,
    ) -> Result<T> {
        if let Self::User(endpoint) = self {
            endpoint.ensure_live()?;
        }
        cancel.check()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("creating file transfer runtime")?;
        match self {
            Self::User(endpoint) => endpoint.with_file_stream(request, cancel, &runtime, run),
            Self::Agent { socket, wrap } => {
                let operation = wrap(request);
                ensure!(
                    matches!(operation, Operation::Agent { .. }),
                    "expected authenticated agent file operation"
                );
                let stream = runtime.block_on(async {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => bail!("file transfer canceled"),
                        stream = tokio::net::UnixStream::connect(socket) => {
                            Ok::<_, anyhow::Error>(stream?.into_std()?)
                        }
                    }
                })?;
                with_cancel(stream, cancel, &runtime, |mut stream| {
                    let admission = transport::file_admission(stream.socket(), None, operation)?;
                    run(stream, admission)
                })
            }
            Self::Relay { connect } => {
                let (stream, admission) = connect(request)?;
                with_cancel(stream, cancel, &runtime, |stream| run(stream, admission))
            }
        }
    }

    /// Upload from byte zero on this worker. Progress counts source bytes read, not durable acceptance.
    /// Only a finalized receipt or a subsequent authorized status query establishes success.
    /// An absent or mismatched receipt after FIN leaves the outcome unknown; never replay the upload.
    /// Path metadata detects ordinary edits, not every concurrent in-place write. The receipt
    /// identifies the byte stream read at Send, which can mix versions if another process writes
    /// concurrently; it does not attest to an atomic selection-time image.
    pub fn upload(
        &self,
        channel: &ChannelId,
        key: &str,
        source: &mut Source,
        metadata: UploadMetadata<'_>,
        cancel: &CancellationToken,
        progress: impl FnMut(u64),
    ) -> Result<AttachmentDescriptor> {
        let cancel = self.cancellation(cancel);
        source.verify()?;
        source.file.rewind()?;
        let spec = AttachmentFileSpec {
            display_name: metadata.display_name.into(),
            mime_type: metadata.media_type.into(),
            byte_len: source.len(),
            download_only: false,
            alt_text: metadata.alt_text.map(str::to_owned),
        };
        spec.validate()?;
        self.request(
            ChannelRequest::BeginFile {
                channel_id: channel.clone(),
                key: key.into(),
                spec,
            },
            &cancel,
            |mut stream, reply| {
                if let Payload::Control(value) = &reply
                    && let Some(bulk::Admission::Ready) = bulk::Admission::parse(value)
                {
                    let mut source_reader = Progress {
                        inner: &source.file,
                        bytes: 0,
                        report: progress,
                        cancel: &cancel,
                    };
                    let fin = bulk::send_body(&mut source_reader, stream.socket(), source.len())?;
                    cancel.check()?;
                    source.verify()?;
                    let reply = stream.finish(&fin)?;
                    return uploaded(reply)
                        .and_then(|attachment| {
                            self.match_upload(attachment, source, metadata, fin.digest())
                        })
                        .map_err(transport::mark_outcome_unknown);
                }

                let attachment = uploaded(reply)?;
                // Reusing a key cannot turn another same-size file into this Send.
                let digest = source.copy_to(&mut io::sink(), &cancel)?;
                self.match_upload(attachment, source, metadata, &digest)
                    .context("upload key already finalized for a different source")
            },
        )
    }

    fn match_upload(
        &self,
        attachment: AttachmentDescriptor,
        source: &Source,
        metadata: UploadMetadata<'_>,
        digest: &[u8; 32],
    ) -> Result<AttachmentDescriptor> {
        let file = self.file(&attachment)?;
        ensure!(
            attachment.media_type == AttachmentMediaType::File
                && u64::from(attachment.byte_len) == source.len()
                && decode_digest(&file.sha256)? == *digest
                && file.display_name == metadata.display_name
                && file.mime_type == metadata.media_type
                && attachment.alt_text.as_deref() == metadata.alt_text,
            "finalized upload does not match the selected source"
        );
        Ok(attachment)
    }

    /// Query the original key on this worker without changing anything. Missing or expired
    /// returns `None`; an active transfer returns an error rather than permission to restart.
    /// Caller cancellation or attachment retirement interrupts the query.
    pub fn status(
        &self,
        channel: &ChannelId,
        key: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<AttachmentDescriptor>> {
        self.request(
            ChannelRequest::FileStatus {
                channel_id: channel.clone(),
                key: key.into(),
            },
            &self.cancellation(cancel),
            |_, reply| {
                if let Payload::Control(value) = &reply {
                    match bulk::Admission::parse(value) {
                        Some(bulk::Admission::Missing) => return Ok(None),
                        Some(bulk::Admission::Active) => {
                            bail!("file transfer is still active; do not restart");
                        }
                        _ => {}
                    }
                }
                let descriptor = uploaded(reply)?;
                self.file(&descriptor)?;
                Ok(Some(descriptor))
            },
        )
    }

    /// Resolve on this worker under current channel read authority, until caller cancellation
    /// or attachment retirement. A remote `host_path` is metadata, not a client path.
    pub fn resolve(
        &self,
        channel: &ChannelId,
        id: &AttachmentId,
        cancel: &CancellationToken,
    ) -> Result<AttachmentDescriptor> {
        self.resolve_with(channel, id, &self.cancellation(cancel))
    }

    fn resolve_with(
        &self,
        channel: &ChannelId,
        id: &AttachmentId,
        cancel: &TransferCancellation<'_>,
    ) -> Result<AttachmentDescriptor> {
        self.request(
            ChannelRequest::ResolveAttachment {
                channel_id: channel.clone(),
                attachment_id: id.clone(),
            },
            cancel,
            |_, reply| {
                let attachment = resolved(reply, id)?;
                self.file(&attachment)?;
                Ok(attachment)
            },
        )
    }

    fn file<'a>(&self, attachment: &'a AttachmentDescriptor) -> Result<&'a AttachmentFile> {
        let file = attachment
            .file
            .as_ref()
            .context("attachment omitted verified file reference")?;
        file.validate()?;
        if let Self::User(endpoint) = self {
            ensure!(
                endpoint.attachment_session() == Some(file.session_id.as_str()),
                "attachment belongs to a different session"
            );
        }
        Ok(file)
    }

    fn remote(&self) -> bool {
        matches!(self, Self::User(endpoint) if endpoint.is_remote())
    }

    fn remote_file<T>(
        &self,
        channel: &ChannelId,
        id: &AttachmentId,
        cancel: &TransferCancellation<'_>,
        receive: impl FnOnce(&mut UnixStream, AttachmentDescriptor) -> Result<T>,
    ) -> Result<T> {
        self.request(
            ChannelRequest::ReadFile {
                channel_id: channel.clone(),
                attachment_id: id.clone(),
            },
            cancel,
            |mut stream, reply| {
                let attachment = resolved(reply, id)?;
                self.file(&attachment)?;
                receive(stream.socket(), attachment)
            },
        )
    }

    /// Read one original file attachment into memory for a bounded preview on this worker.
    /// Rechecks current channel access, verifies the file's length and digest, and returns
    /// `None` when the stored bytes exceed `limit` without allocating them.
    pub(crate) fn read_file_bytes(
        &self,
        channel: &ChannelId,
        id: &AttachmentId,
        limit: usize,
        cancel: &CancellationToken,
    ) -> Result<Option<(AttachmentDescriptor, Vec<u8>)>> {
        let cancel = self.cancellation(cancel);
        if self.remote() {
            return self.remote_file(channel, id, &cancel, |stream, attachment| {
                let file = self.file(&attachment)?;
                ensure!(
                    attachment.media_type == AttachmentMediaType::File,
                    "attachment is not a file"
                );
                let expected = decode_digest(&file.sha256)?;
                let length = u64::from(attachment.byte_len);
                let count = usize::try_from(length).context("attachment length")?;
                if count > limit {
                    return Ok(None);
                }
                let mut bytes = Vec::new();
                bytes
                    .try_reserve_exact(count)
                    .map_err(|_| anyhow::anyhow!("reserve attachment bytes"))?;
                let digest = receive_file(stream, &mut bytes, length)?;
                ensure!(digest == expected, "attachment digest mismatch");
                Ok(Some((attachment, bytes)))
            });
        }
        let attachment = self.resolve_with(channel, id, &cancel)?;
        let file = self.file(&attachment)?;
        ensure!(
            attachment.media_type == AttachmentMediaType::File,
            "attachment is not a file"
        );
        let expected = decode_digest(&file.sha256)?;
        let length = u64::from(attachment.byte_len);
        let count = usize::try_from(length).context("attachment length")?;
        if count > limit {
            return Ok(None);
        }
        let mut source = Source::open(&file.host_path)?;
        ensure!(source.len() == length, "attachment length mismatch");
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(count)
            .map_err(|_| anyhow::anyhow!("reserve attachment bytes"))?;
        let digest = source.copy_to(&mut bytes, &cancel)?;
        ensure!(digest == expected, "attachment digest mismatch");
        Ok(Some((attachment, bytes)))
    }

    /// Save verified bytes beside `dest`, then atomically publish. `overwrite` requires explicit consent.
    /// Local callers copy the authorized artifact; a local access error never triggers a remote fetch.
    pub fn download(
        &self,
        channel: &ChannelId,
        id: &AttachmentId,
        dest: &Path,
        overwrite: bool,
        cancel: &CancellationToken,
    ) -> Result<AttachmentDescriptor> {
        let cancel = self.cancellation(cancel);
        if self.remote() {
            if !overwrite && let Err(error) = local::check_download_available(dest) {
                // Preserve authorization errors without opening a bulk read.
                self.resolve_with(channel, id, &cancel)?;
                return Err(error);
            }
            return self.remote_file(channel, id, &cancel, |stream, attachment| {
                let digest = decode_digest(&self.file(&attachment)?.sha256)?;
                let length = u64::from(attachment.byte_len);
                local::download(dest, None, overwrite, length, digest, &cancel, |out| {
                    receive_file(stream, out, length)
                })?;
                Ok(attachment)
            });
        }
        let attachment = self.resolve_with(channel, id, &cancel)?;
        let file = self.file(&attachment)?;
        let digest = decode_digest(&file.sha256)?;
        let length = u64::from(attachment.byte_len);
        let protected = local::protected_directory(
            file.host_path
                .parent()
                .context("missing attachment artifact directory")?,
        )?;
        let mut source = Source::open(&file.host_path)?;
        ensure!(source.len() == length, "attachment length mismatch");
        local::download(
            dest,
            Some(&protected),
            overwrite,
            length,
            digest,
            &cancel,
            |out| source.copy_to(out, &cancel),
        )?;
        Ok(attachment)
    }

    /// Resolve under current read authority and verify the exact selected attachment.
    /// Reuse a suitable immutable same-host snapshot; otherwise materialize a private non-executable
    /// cache copy. Python labels always get a `.txt` copy for plain-text dispatch.
    pub fn open_path(
        &self,
        channel: &ChannelId,
        expected: &AttachmentDescriptor,
        cache_root: Option<&Path>,
        cancel: &CancellationToken,
    ) -> Result<OpenTarget> {
        let cancel = self.cancellation(cancel);
        let attachment = self.resolve_with(channel, &expected.id, &cancel)?;
        ensure!(
            if expected.file.is_some() {
                &attachment == expected
            } else {
                attachment.byte_len == expected.byte_len
                    && attachment.media_type == expected.media_type
            },
            "attachment changed before Open; refresh the channel"
        );
        let file = attachment.file.as_ref().expect("resolved file metadata");
        let length = u64::from(attachment.byte_len);
        let digest = decode_digest(&file.sha256)?;
        let plain_text = is_python_label(&file.display_name, &file.mime_type);
        let remote = self.remote();
        let mut source = if remote {
            None
        } else {
            let mut source = Source::open(&file.host_path)?;
            ensure!(source.len() == length, "attachment length mismatch");
            if !plain_text && source.reusable_for_open(&file.display_name)? {
                ensure!(
                    source.copy_to(&mut io::sink(), &cancel)? == digest,
                    "attachment digest mismatch"
                );
                return Ok(OpenTarget { source, plain_text });
            }
            Some(source)
        };
        let cache_root = cache_root.context(
            "Set an absolute XDG_CACHE_HOME or HOME for the desktop attachment cache, or save a copy",
        )?;
        let name = if plain_text {
            "source.txt"
        } else {
            &file.display_name
        };
        let source = local::cache_verified(cache_root, name, length, digest, &cancel, |out| {
            if let Some(source) = &mut source {
                source.copy_to(out, &cancel)
            } else {
                self.remote_file(channel, &attachment.id, &cancel, |stream, current| {
                    ensure!(current == attachment, "attachment changed before download");
                    receive_file(stream, out, length)
                })
            }
        })?;
        Ok(OpenTarget { source, plain_text })
    }
}

fn receive_file<W: Write>(stream: &mut UnixStream, out: &mut W, length: u64) -> Result<[u8; 32]> {
    let digest = bulk::receive(stream, out, length)?;
    let mut extra = [0];
    ensure!(
        stream.read(&mut extra)? == 0,
        "bytes after bulk download FIN"
    );
    Ok(digest)
}

fn uploaded(reply: Payload) -> Result<AttachmentDescriptor> {
    let Payload::Channels(ChannelResponse::AttachmentResolved { attachment }) = reply else {
        bail!("missing finalized upload receipt");
    };
    Ok(attachment)
}

fn resolved(reply: Payload, id: &AttachmentId) -> Result<AttachmentDescriptor> {
    let Payload::Channels(ChannelResponse::AttachmentResolved { attachment }) = reply else {
        bail!("missing resolved attachment");
    };
    ensure!(&attachment.id == id, "attachment identity changed");
    Ok(attachment)
}

fn decode_digest(s: &str) -> Result<[u8; 32]> {
    ensure!(
        s.len() == 64 && s.is_ascii(),
        "invalid stored attachment digest"
    );
    let mut out = [0; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)?;
    }
    Ok(out)
}

struct Progress<'a, R, F> {
    inner: R,
    bytes: u64,
    report: F,
    cancel: &'a TransferCancellation<'a>,
}
impl<R: Read, F: FnMut(u64)> Read for Progress<'_, R, F> {
    fn read(&mut self, dest: &mut [u8]) -> io::Result<usize> {
        if self.cancel.is_cancelled() {
            return Err(canceled_before_fin());
        }
        let n = self.inner.read(dest)?;
        if n != 0 {
            self.bytes += n as u64;
            (self.report)(self.bytes);
        }
        Ok(n)
    }
}

pub(crate) struct TransferCancellation<'a> {
    user: &'a CancellationToken,
    lease: Option<&'a CancellationToken>,
}

impl<'a> TransferCancellation<'a> {
    pub(super) fn new(user: &'a CancellationToken) -> Self {
        Self { user, lease: None }
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.user.is_cancelled() || self.lease.is_some_and(CancellationToken::is_cancelled)
    }

    pub(crate) fn user(&self) -> &CancellationToken {
        self.user
    }

    fn check(&self) -> Result<()> {
        ensure!(!self.is_cancelled(), "file transfer canceled");
        Ok(())
    }

    pub(crate) async fn cancelled(&self) {
        match self.lease {
            Some(lease) => tokio::select! {
                _ = lease.cancelled() => (),
                _ = self.user.cancelled() => (),
            },
            None => self.user.cancelled().await,
        }
    }
}

pub(crate) struct FileStream<'a> {
    socket: UnixStream,
    cancel: &'a TransferCancellation<'a>,
    runtime: &'a Runtime,
    handoff: &'a CancellationToken,
}

impl FileStream<'_> {
    pub(crate) fn socket(&mut self) -> &mut UnixStream {
        &mut self.socket
    }

    fn finish(self, fin: &bulk::PendingFin) -> Result<Payload> {
        // Hand off from the blocking I/O watcher before the FIN write. In the
        // new phase, cancellation races only the nonblocking write, never the
        // receipt. A pending or partial FIN leaves no completed transfer.
        self.handoff.cancel();
        self.socket.set_nonblocking(true)?;
        let bytes = fin.encode();
        self.runtime.block_on(async {
            let mut socket = tokio::net::UnixStream::from_std(self.socket)?;
            tokio::time::timeout(transport::FILE_STREAM_TIMEOUT, async {
                let mut remaining = bytes.as_slice();
                while !remaining.is_empty() {
                    tokio::select! {
                        biased;
                        _ = self.cancel.cancelled() => return Err(canceled_before_fin()),
                        ready = socket.writable() => ready?,
                    }
                    if self.cancel.is_cancelled() {
                        return Err(canceled_before_fin());
                    }
                    match socket.try_write(remaining) {
                        Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                        Ok(n) => remaining = &remaining[n..],
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                        Err(error) => return Err(error),
                    }
                }
                Ok::<_, io::Error>(())
            })
            .await
            .map_err(io::Error::from)
            .and_then(|result| result)
            .context("writing bulk FIN")?;
            transport::file_receipt(&mut socket).await
        })
    }
}

fn canceled_before_fin() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "file upload canceled before FIN",
    )
}

/// Run an interruptible blocking exchange on a caller-owned stream (for
/// example, a relay's admission or descriptor handoff). Cancellation before
/// starting does not run the exchange; in flight it shuts down the socket to
/// unblock I/O. Once this function returns, cancellation no longer affects
/// the socket. Do not use this to wait for a mutation receipt after upload FIN.
/// This configures blocking mode and bounded per-I/O socket deadlines.
pub fn with_cancellable_stream<T>(
    stream: &mut UnixStream,
    cancel: &CancellationToken,
    run: impl FnOnce(&mut UnixStream) -> Result<T>,
) -> Result<T> {
    let cancel = TransferCancellation::new(cancel);
    let interrupt = configure_stream(stream, &cancel)?;
    watch_stream(interrupt, &cancel, |_| run(stream))
}

pub(crate) fn with_cancel<T>(
    stream: UnixStream,
    cancel: &TransferCancellation<'_>,
    runtime: &Runtime,
    run: impl FnOnce(FileStream<'_>) -> Result<T>,
) -> Result<T> {
    let interrupt = configure_stream(&stream, cancel)?;
    watch_stream(interrupt, cancel, |handoff| {
        run(FileStream {
            socket: stream,
            cancel,
            runtime,
            handoff,
        })
    })
}

fn configure_stream(stream: &UnixStream, cancel: &TransferCancellation<'_>) -> Result<UnixStream> {
    cancel.check()?;
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(transport::FILE_STREAM_TIMEOUT))?;
    stream.set_write_timeout(Some(transport::FILE_STREAM_TIMEOUT))?;
    Ok(stream.try_clone()?)
}

fn watch_stream<T>(
    interrupt: UnixStream,
    cancel: &TransferCancellation<'_>,
    run: impl FnOnce(&CancellationToken) -> Result<T>,
) -> Result<T> {
    let handoff = CancellationToken::new();
    std::thread::scope(|scope| {
        let _done = handoff.clone().drop_guard();
        let handoff = &handoff;
        std::thread::Builder::new()
            .name("bkpr-file-cancel".into())
            .spawn_scoped(scope, move || {
                futures::executor::block_on(async {
                    tokio::select! {
                        biased;
                        _ = handoff.cancelled() => (),
                        _ = cancel.cancelled() => {
                            // If cancellation was observed before handoff, FIN's
                            // own cancellation check also prevents any write.
                            if !handoff.is_cancelled() {
                                let _ = interrupt.shutdown(Shutdown::Both);
                            }
                        }
                    }
                });
            })?;
        cancel.check()?;
        run(handoff)
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn python_editor_routing_uses_filename_or_mime_not_content_eligibility() {
        for (name, mime) in [
            ("script.PY", "application/octet-stream"),
            ("window.PyW", "text/plain"),
            ("script.py. ", "application/octet-stream"),
            ("types.pyi", "text/plain"),
            ("module.pyc", "application/octet-stream"),
            ("tool.pyz", "application/zip"),
            ("entrypoint", "application/x-python-bytecode"),
            ("entrypoint", "Text/X-Python"),
            ("entrypoint.txt", "Application/X-Python"),
        ] {
            assert!(super::is_python_label(name, mime), "{name}: {mime}");
        }
        assert!(!super::is_python_label("script.py.pdf", "application/pdf"));
        assert!(!super::is_python_label(
            "source",
            "application/x-python-unknown"
        ));
    }

    use super::*;
    use sha2::{Digest, Sha256};
    use std::{fs, io::Write, os::unix::fs::PermissionsExt};

    #[test]
    fn retiring_lease_cancels_fin_waiting_on_socket_capacity() {
        let (mut socket, mut peer) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        let mut queued = 0;
        for chunk in [&[0; 8192][..], &[0][..]] {
            loop {
                match socket.write(chunk) {
                    Ok(n) => queued += n,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) => panic!("{error}"),
                }
            }
        }
        assert!(queued > 0);
        let user = CancellationToken::new();
        let lease = CancellationToken::new();
        let cancel = TransferCancellation {
            user: &user,
            lease: Some(&lease),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = with_cancel(socket, &cancel, &runtime, |file| {
            let handoff = file.handoff;
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    futures::executor::block_on(handoff.cancelled());
                    lease.cancel();
                });
                let fin = bulk::send_body(&mut io::empty(), &mut io::sink(), 0)?;
                file.finish(&fin)
            })
        })
        .unwrap_err();
        assert!(!transport::outcome_unknown(&error));
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::ConnectionAborted
        );
        assert_eq!(io::copy(&mut peer, &mut io::sink()).unwrap(), queued as u64);
    }

    #[test]
    fn cancellable_relay_exchange_does_not_keep_watching_the_handed_off_stream() {
        let (mut socket, mut peer) = UnixStream::pair().unwrap();
        let cancel = CancellationToken::new();
        with_cancellable_stream(&mut socket, &cancel, |_| Ok(())).unwrap();
        cancel.cancel();
        assert!(
            with_cancellable_stream(&mut socket, &cancel, |_| -> Result<()> {
                panic!("a pre-canceled exchange must not start")
            })
            .is_err()
        );
        socket.write_all(b"ok").unwrap();
        let mut message = [0; 2];
        peer.read_exact(&mut message).unwrap();
        assert_eq!(&message, b"ok");
    }

    #[test]
    fn same_host_download_checks_length_before_entering_the_destination() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("artifact");
        std::fs::write(&source, b"longer than declared").unwrap();
        let attachment = AttachmentDescriptor {
            id: AttachmentId("fixture-attachment".into()),
            media_type: AttachmentMediaType::File,
            alt_text: None,
            byte_len: 1,
            file: Some(AttachmentFile {
                session_id: "fixture-session".into(),
                host_path: source,
                display_name: "source.txt".into(),
                mime_type: "text/plain".into(),
                sha256: "0".repeat(64),
                download_only: false,
            }),
        };
        let connect = |request| {
            assert!(matches!(request, ChannelRequest::ResolveAttachment { .. }));
            let (socket, _peer) = UnixStream::pair()?;
            Ok((
                socket,
                Payload::Channels(ChannelResponse::AttachmentResolved {
                    attachment: attachment.clone(),
                }),
            ))
        };
        let error = TransferClient::Relay { connect: &connect }
            .download(
                &ChannelId("fixture-channel".into()),
                &attachment.id,
                &directory.path().join("absent").join("download"),
                false,
                &CancellationToken::new(),
            )
            .unwrap_err();
        assert_eq!(error.to_string(), "attachment length mismatch");
    }

    #[test]
    fn open_preserves_attachment_bytes_and_verifies_the_handoff_inode() {
        let bytes = b"\x7fELF\0<!doctype html>\xc3[Desktop Entry]";
        for (display_name, host_leaf, mime_type, mode, suffix, plain_text, cache_copy) in [
            (
                "report.md",
                "snapshot.md",
                "text/markdown",
                0o400,
                Some("md"),
                false,
                false,
            ),
            (
                "index.HTML",
                "snapshot",
                "text/html",
                0o400,
                Some("html"),
                false,
                true,
            ),
            (
                "attachment",
                "snapshot",
                "application/octet-stream",
                0o400,
                None,
                false,
                false,
            ),
            (
                "tool.custom",
                "snapshot.custom",
                "application/octet-stream",
                0o700,
                Some("custom"),
                false,
                true,
            ),
            (
                "script.PY",
                "snapshot.py",
                "application/octet-stream",
                0o400,
                Some("txt"),
                true,
                true,
            ),
            (
                "input.bin",
                "snapshot.bin",
                "text/x-python",
                0o400,
                Some("txt"),
                true,
                true,
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap();
            let host_path = root.join(host_leaf);
            fs::write(&host_path, bytes).unwrap();
            fs::set_permissions(&host_path, fs::Permissions::from_mode(mode)).unwrap();
            let file = AttachmentFile {
                session_id: "fixture-session".into(),
                host_path: host_path.clone(),
                display_name: display_name.into(),
                mime_type: mime_type.into(),
                sha256: format!("{:x}", Sha256::digest(bytes)),
                download_only: true,
            };
            let attachment = AttachmentDescriptor {
                id: AttachmentId("fixture-attachment".into()),
                media_type: AttachmentMediaType::File,
                alt_text: None,
                byte_len: bytes.len() as u32,
                file: Some(file),
            };
            let channel = ChannelId("fixture-channel".into());
            let connect = |request| {
                let ChannelRequest::ResolveAttachment {
                    channel_id,
                    attachment_id,
                } = request
                else {
                    panic!("expected Open to resolve under current authority");
                };
                assert_eq!(channel_id, channel);
                assert_eq!(attachment_id, attachment.id);
                let (socket, _peer) = UnixStream::pair()?;
                Ok((
                    socket,
                    Payload::Channels(ChannelResponse::AttachmentResolved {
                        attachment: attachment.clone(),
                    }),
                ))
            };
            let client = TransferClient::Relay { connect: &connect };
            let cancel = CancellationToken::new();
            let cache = root.join("cache");
            let target = client
                .open_path(&channel, &attachment, Some(&cache), &cancel)
                .unwrap();
            assert_eq!(target.plain_text(), plain_text);
            let path = target.path().unwrap();
            assert_eq!(path.extension().and_then(|ext| ext.to_str()), suffix);
            assert_eq!(path.starts_with(&cache), cache_copy);
            if !cache_copy {
                assert_eq!(path, host_path);
            }
            if plain_text {
                let hash = &attachment.file.as_ref().unwrap().sha256;
                assert_eq!(path, cache.join(format!("{hash}.txt")));
                let downloads = root.join("downloads");
                fs::create_dir(&downloads).unwrap();
                let saved = downloads.join(display_name);
                client
                    .download(&channel, &attachment.id, &saved, false, &cancel)
                    .unwrap();
                assert_eq!(fs::read(saved).unwrap(), bytes);
            }
            assert_eq!(fs::read(path).unwrap(), bytes);
            assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o7177, 0);

            fs::rename(path, root.join("verified-previous-inode")).unwrap();
            fs::write(path, bytes).unwrap();
            assert!(target.path().is_err());
        }
    }

    #[test]
    fn open_rejects_a_changed_identity_or_wrong_digest() {
        let directory = tempfile::tempdir().unwrap();
        let host_path = directory.path().join("snapshot");
        fs::write(&host_path, b"wrong bytes").unwrap();
        fs::set_permissions(&host_path, fs::Permissions::from_mode(0o400)).unwrap();
        let attachment = AttachmentDescriptor {
            id: AttachmentId("fixture-attachment".into()),
            media_type: AttachmentMediaType::File,
            alt_text: None,
            byte_len: 11,
            file: Some(AttachmentFile {
                session_id: "fixture-session".into(),
                host_path,
                display_name: "attachment".into(),
                mime_type: "application/octet-stream".into(),
                sha256: format!("{:x}", Sha256::digest(b"right bytes")),
                download_only: false,
            }),
        };
        let connect = |_| {
            let (socket, _peer) = UnixStream::pair()?;
            Ok((
                socket,
                Payload::Channels(ChannelResponse::AttachmentResolved {
                    attachment: attachment.clone(),
                }),
            ))
        };
        let client = TransferClient::Relay { connect: &connect };
        let channel = ChannelId("fixture-channel".into());
        let cancel = CancellationToken::new();
        let mut stale = attachment.clone();
        stale.file.as_mut().unwrap().sha256 = "0".repeat(64);
        assert_eq!(
            client
                .open_path(&channel, &stale, None, &cancel)
                .unwrap_err()
                .to_string(),
            "attachment changed before Open; refresh the channel"
        );
        assert_eq!(
            client
                .open_path(&channel, &attachment, None, &cancel)
                .unwrap_err()
                .to_string(),
            "attachment digest mismatch"
        );
    }

    #[test]
    fn bounded_file_read_returns_verified_original_bytes_and_honors_limit() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let host_path = root.join("inline.png");
        let bytes = b"\x89PNG\r\n\x1a\npreview";
        fs::write(&host_path, bytes).unwrap();
        let file = AttachmentFile {
            session_id: "fixture-session".into(),
            host_path,
            display_name: "inline.png".into(),
            mime_type: "image/png".into(),
            sha256: format!("{:x}", Sha256::digest(bytes)),
            download_only: false,
        };
        let attachment = AttachmentDescriptor {
            id: AttachmentId("fixture-attachment".into()),
            media_type: AttachmentMediaType::File,
            alt_text: None,
            byte_len: bytes.len() as u32,
            file: Some(file),
        };
        let channel = ChannelId("fixture-channel".into());
        let connect = |request| {
            let ChannelRequest::ResolveAttachment {
                channel_id,
                attachment_id,
            } = request
            else {
                panic!("expected resolve");
            };
            assert_eq!(channel_id, channel);
            assert_eq!(attachment_id, attachment.id);
            let (socket, _peer) = UnixStream::pair()?;
            Ok((
                socket,
                Payload::Channels(ChannelResponse::AttachmentResolved {
                    attachment: attachment.clone(),
                }),
            ))
        };
        let client = TransferClient::Relay { connect: &connect };
        let cancel = CancellationToken::new();
        let (resolved, read) = client
            .read_file_bytes(&channel, &attachment.id, usize::MAX, &cancel)
            .unwrap()
            .unwrap();
        assert_eq!(resolved, attachment);
        assert_eq!(read.as_slice(), &bytes[..]);
        assert!(
            client
                .read_file_bytes(&channel, &attachment.id, bytes.len() - 1, &cancel)
                .unwrap()
                .is_none()
        );

        let mut stale = attachment.clone();
        stale.file.as_mut().unwrap().sha256 = "0".repeat(64);
        let bad_connect = move |_| {
            let (socket, _peer) = UnixStream::pair()?;
            Ok((
                socket,
                Payload::Channels(ChannelResponse::AttachmentResolved {
                    attachment: stale.clone(),
                }),
            ))
        };
        let bad = TransferClient::Relay {
            connect: &bad_connect,
        };
        assert!(
            bad.read_file_bytes(&channel, &attachment.id, usize::MAX, &cancel)
                .is_err()
        );
    }
}
