//! Worker-only immutable file capture, verified downloads and local Open paths.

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
    time::Duration,
};
use tokio_util::sync::CancellationToken;

/// Guess an advisory MIME type from the display basename, never from file contents.
/// Unknown extensions use `application/octet-stream`.
pub fn mime_from_name(name: &str) -> &'static str {
    mime_guess::from_path(name)
        .first_raw()
        .unwrap_or("application/octet-stream")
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
        connect: &'a dyn Fn(ChannelRequest) -> Result<(UnixStream, Payload)>,
    },
}

impl TransferClient<'_> {
    fn request<T>(
        &self,
        request: ChannelRequest,
        cancel: &CancellationToken,
        run: impl FnOnce(&mut UnixStream, Payload) -> Result<T>,
    ) -> Result<T> {
        check_cancel(cancel)?;
        match self {
            Self::User(endpoint) => endpoint.with_file_stream(request, cancel, run),
            Self::Agent { socket, wrap } => {
                let operation = wrap(request);
                ensure!(
                    matches!(operation, Operation::Agent { .. }),
                    "expected authenticated agent file operation"
                );
                let mut stream = UnixStream::connect(socket)?;
                with_cancel(&mut stream, cancel, |stream| {
                    let admission = transport::file_admission(stream, None, operation)?;
                    run(stream, admission)
                })
            }
            Self::Relay { connect } => {
                let (mut stream, admission) = connect(request)?;
                with_cancel(&mut stream, cancel, |stream| run(stream, admission))
            }
        }
    }

    /// Upload from byte zero on this worker. Progress counts source bytes read, not durable acceptance.
    /// Only a finalized receipt or a subsequent authorized status query establishes success.
    pub fn upload(
        &self,
        channel: &ChannelId,
        key: &str,
        source: &mut Source,
        metadata: UploadMetadata<'_>,
        cancel: &CancellationToken,
        progress: impl FnMut(u64),
    ) -> Result<AttachmentDescriptor> {
        source.verify()?;
        source.file.rewind()?;
        let spec = AttachmentFileSpec {
            display_name: metadata.display_name.into(),
            mime_type: metadata.media_type.into(),
            byte_len: source.len(),
            download_only: source.executable(),
            alt_text: metadata.alt_text.map(str::to_owned),
        };
        spec.validate()?;
        self.request(
            ChannelRequest::BeginFile {
                channel_id: channel.clone(),
                key: key.into(),
                spec,
            },
            cancel,
            |stream, reply| {
                let (digest, attachment) = match reply {
                    Payload::Control(value) if flag(&value, "ready") => {
                        let mut source_reader = Progress {
                            inner: &source.file,
                            bytes: 0,
                            report: progress,
                            cancel,
                        };
                        let mut finishing = false;
                        let digest = bulk::send(&mut source_reader, stream, source.len(), |_| {
                            check_cancel(cancel)?;
                            source.verify()?;
                            finishing = true;
                            Ok(())
                        })
                        .map_err(|error| {
                            if finishing {
                                transport::mark_outcome_unknown(error)
                            } else {
                                error
                            }
                        })?;
                        let attachment = uploaded(transport::file_receipt(stream)?)
                            .map_err(transport::mark_outcome_unknown)?;
                        (digest, attachment)
                    }
                    reply => {
                        let attachment = uploaded(reply)?;
                        // Reusing a key cannot turn another same-size file into this Send.
                        let digest = source.copy_to(&mut io::sink(), cancel)?;
                        (digest, attachment)
                    }
                };
                let file = self.file(&attachment)?;
                ensure!(
                    u64::from(attachment.byte_len) == source.len()
                        && decode_digest(&file.sha256)? == digest
                        && file.display_name == metadata.display_name
                        && file.mime_type == metadata.media_type
                        && attachment.alt_text.as_deref() == metadata.alt_text
                        && (!source.executable() || file.download_only),
                    "finalized upload does not match the selected source"
                );
                Ok(attachment)
            },
        )
    }

    /// Query the original key without changing anything. Missing or expired returns `None`;
    /// an active transfer returns an error rather than permission to restart.
    pub fn status(&self, channel: &ChannelId, key: &str) -> Result<Option<AttachmentDescriptor>> {
        self.request(
            ChannelRequest::FileStatus {
                channel_id: channel.clone(),
                key: key.into(),
            },
            &CancellationToken::new(),
            |_, reply| {
                if matches!(&reply, Payload::Control(value) if flag(value,"missing")) {
                    return Ok(None);
                }
                ensure!(
                    !matches!(&reply, Payload::Control(value) if flag(value,"active")),
                    "file transfer is still active; do not restart"
                );
                let descriptor = uploaded(reply)?;
                self.file(&descriptor)?;
                Ok(Some(descriptor))
            },
        )
    }

    /// Resolve under current channel read authority. A remote `host_path` is metadata, not a client path.
    pub fn resolve(&self, channel: &ChannelId, id: &AttachmentId) -> Result<AttachmentDescriptor> {
        self.resolve_with(channel, id, &CancellationToken::new())
    }

    fn resolve_with(
        &self,
        channel: &ChannelId,
        id: &AttachmentId,
        cancel: &CancellationToken,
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
        cancel: &CancellationToken,
        receive: impl FnOnce(&mut UnixStream, AttachmentDescriptor) -> Result<T>,
    ) -> Result<T> {
        self.request(
            ChannelRequest::ReadFile {
                channel_id: channel.clone(),
                attachment_id: id.clone(),
            },
            cancel,
            |stream, reply| {
                let attachment = resolved(reply, id)?;
                self.file(&attachment)?;
                receive(stream, attachment)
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
        if self.remote() {
            return self.remote_file(channel, id, cancel, |stream, attachment| {
                let digest = decode_digest(&self.file(&attachment)?.sha256)?;
                let length = u64::from(attachment.byte_len);
                local::download(dest, overwrite, length, digest, cancel, |out| {
                    receive_file(stream, out, length)
                })?;
                Ok(attachment)
            });
        }
        let attachment = self.resolve_with(channel, id, cancel)?;
        let file = self.file(&attachment)?;
        let digest = decode_digest(&file.sha256)?;
        local::download(
            dest,
            overwrite,
            u64::from(attachment.byte_len),
            digest,
            cancel,
            |out| Source::open(&file.host_path)?.copy_to(out, cancel),
        )?;
        Ok(attachment)
    }

    /// Reauthorize Open, reject download-only files, and return a verified path on this client.
    /// Remote originals enter the private cache only on a miss. Does not launch a viewer.
    pub fn open_path(
        &self,
        channel: &ChannelId,
        id: &AttachmentId,
        cache_root: &Path,
        cancel: &CancellationToken,
    ) -> Result<PathBuf> {
        let attachment = self.resolve_with(channel, id, cancel)?;
        let file = self.file(&attachment)?;
        ensure!(!file.download_only, "attachment is download-only");
        let length = u64::from(attachment.byte_len);
        let digest = decode_digest(&file.sha256)?;
        if !self.remote() {
            let source = local::verified_source(&file.host_path, length, digest, cancel)?;
            ensure!(
                !source.executable(),
                "local attachment is executable; download only"
            );
            return Ok(file.host_path.clone());
        }
        local::cached_open(cache_root, length, digest, cancel, |out| {
            self.remote_file(channel, id, cancel, |stream, current| {
                ensure!(current == attachment, "attachment changed before download");
                receive_file(stream, out, length)
            })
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

fn flag(value: &serde_json::Value, name: &str) -> bool {
    value.as_object().is_some_and(|object| {
        object.len() == 1 && object.get(name).and_then(serde_json::Value::as_bool) == Some(true)
    })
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
    cancel: &'a CancellationToken,
}
impl<R: Read, F: FnMut(u64)> Read for Progress<'_, R, F> {
    fn read(&mut self, dest: &mut [u8]) -> io::Result<usize> {
        if self.cancel.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "file upload canceled",
            ));
        }
        let n = self.inner.read(dest)?;
        if n != 0 {
            self.bytes += n as u64;
            (self.report)(self.bytes);
        }
        Ok(n)
    }
}

fn check_cancel(cancel: &CancellationToken) -> Result<()> {
    ensure!(!cancel.is_cancelled(), "file transfer canceled");
    Ok(())
}

pub(crate) fn with_cancel<T>(
    stream: &mut UnixStream,
    cancel: &CancellationToken,
    run: impl FnOnce(&mut UnixStream) -> Result<T>,
) -> Result<T> {
    check_cancel(cancel)?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let interrupt = stream.try_clone()?;
    let complete = CancellationToken::new();
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("bkpr-file-cancel".into())
            .spawn_scoped(scope, || {
                futures::executor::block_on(async {
                    tokio::select! {
                        biased;
                        _ = complete.cancelled() => (),
                        _ = cancel.cancelled() => { let _ = interrupt.shutdown(Shutdown::Both); }
                    }
                });
            })?;
        let _done = complete.clone().drop_guard();
        run(stream)
    })
}
