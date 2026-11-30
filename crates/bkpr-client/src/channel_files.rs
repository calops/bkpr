//! Worker-only file transfers, verified downloads and local Open paths.

mod local;
pub use local::{Source, SourceStamp};

use crate::transport::{self, Endpoint};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{Operation, Payload, bulk, channels::*};
use std::{
    fs::File,
    io::{self, Read, Seek},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
};
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;

pub(crate) const MAX_SOURCE_TEXT_BYTES: u64 = 8 * 1024 * 1024;

/// Guess an advisory MIME type from the display basename, never from file contents.
/// Unknown extensions use `application/octet-stream`.
pub fn mime_from_name(name: &str) -> &'static str {
    source_text_mime(name).unwrap_or_else(|| {
        mime_guess::from_path(name)
            .first_raw()
            .unwrap_or("application/octet-stream")
    })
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
        let restrict_original = source.executable()
            && !is_source_text_label(metadata.display_name, metadata.media_type);
        let spec = AttachmentFileSpec {
            display_name: metadata.display_name.into(),
            mime_type: metadata.media_type.into(),
            byte_len: source.len(),
            download_only: restrict_original,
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
                && attachment.alt_text.as_deref() == metadata.alt_text
                && (!source.executable() || file.download_only),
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

    /// Reauthorize Open, reject download-only files, and return a verified path on this client.
    /// Remote originals enter the private cache only on a miss. Does not launch a viewer.
    /// Verification does not pin the path once an external viewer reopens it.
    pub fn open_path(
        &self,
        channel: &ChannelId,
        id: &AttachmentId,
        cache_root: &Path,
        cancel: &CancellationToken,
    ) -> Result<PathBuf> {
        let cancel = self.cancellation(cancel);
        let attachment = self.resolve_with(channel, id, &cancel)?;
        let file = self.file(&attachment)?;
        ensure!(!file.download_only, "attachment is download-only");
        ensure!(
            !is_source_text_label(&file.display_name, &file.mime_type),
            "source attachments may only be opened as text"
        );
        let length = u64::from(attachment.byte_len);
        let digest = decode_digest(&file.sha256)?;
        if !self.remote() {
            let source = local::verified_source(&file.host_path, length, digest, &cancel)?;
            ensure!(
                !source.executable(),
                "local attachment is executable; download only"
            );
            cancel.check()?;
            return Ok(file.host_path.clone());
        }
        self.cache_verified(
            &attachment,
            channel,
            cache_root,
            local::CacheContent::Attachment(&file.display_name),
            &cancel,
        )
    }

    /// Reauthorize source-text presentation and materialize an inert, verified `.txt` cache copy.
    /// The original path is never returned, even for a same-host session.
    pub(crate) fn open_source_text_path(
        &self,
        channel: &ChannelId,
        expected: &AttachmentDescriptor,
        cache_root: &Path,
        cancel: &CancellationToken,
    ) -> Result<PathBuf> {
        let cancel = self.cancellation(cancel);
        let attachment = self.resolve_with(channel, &expected.id, &cancel)?;
        ensure!(&attachment == expected, "attachment changed before Open");
        let file = self.file(&attachment)?;
        ensure!(
            !file.download_only && is_source_text_label(&file.display_name, &file.mime_type),
            "attachment cannot be opened as source text; use Download instead"
        );
        ensure!(
            u64::from(attachment.byte_len) <= MAX_SOURCE_TEXT_BYTES,
            "attachment is too large to open as source text; use Download instead"
        );
        self.cache_verified(
            &attachment,
            channel,
            cache_root,
            local::CacheContent::SourceText,
            &cancel,
        )
    }

    fn cache_verified(
        &self,
        attachment: &AttachmentDescriptor,
        channel: &ChannelId,
        cache_root: &Path,
        content: local::CacheContent<'_>,
        cancel: &TransferCancellation<'_>,
    ) -> Result<PathBuf> {
        let file = self.file(attachment)?;
        let length = u64::from(attachment.byte_len);
        let digest = decode_digest(&file.sha256)?;
        local::cache_verified(cache_root, content, length, digest, cancel, |out| {
            if self.remote() {
                self.remote_file(channel, &attachment.id, cancel, |stream, current| {
                    ensure!(&current == attachment, "attachment changed before download");
                    receive_file(stream, out, length)
                })
            } else {
                let mut source = Source::open(&file.host_path)?;
                ensure!(source.len() == length, "attachment length mismatch");
                source.copy_to(out, cancel)
            }
        })
    }
}

fn receive_file(stream: &mut UnixStream, out: &mut File, length: u64) -> Result<[u8; 32]> {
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
    use super::*;
    use std::io::Write;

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
}
