//! Single-use channel file connections, independent of native frame stages.

use super::*;
use crate::{
    channels::{FileUploadStart, FileUploadStatus},
    registry::files::{FileAgent, FileChannel},
};
use anyhow::ensure;
use bkpr_protocol::{
    bulk,
    channels::{AttachmentDescriptor, ChannelRequest, ChannelResponse},
};
use std::{
    cell::Cell,
    io::{self, ErrorKind},
    sync::atomic::AtomicUsize,
    time::Instant,
};

const WORKERS: usize = 4;
const IDLE: Duration = Duration::from_secs(10);
const MIN_RATE_BYTES_PER_SECOND: u64 = 64 * 1024;
const DEADLINE_GRACE_SECS: u64 = 30;
const RECHECK: Duration = Duration::from_millis(100);

/// Independent nonwaiting admission for streaming and short status requests.
#[derive(Default)]
pub(super) struct Workers {
    transfers: AtomicUsize,
    status: AtomicUsize,
}

enum Opener {
    Transfer,
    Status,
}

struct Slot<'a>(&'a AtomicUsize);

impl Workers {
    fn claim(&self, opener: Opener) -> Result<Slot<'_>> {
        let (active, full) = match opener {
            Opener::Transfer => (&self.transfers, "session file transfer capacity exhausted"),
            Opener::Status => (&self.status, "session file status capacity exhausted"),
        };
        active
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < WORKERS).then_some(count + 1)
            })
            .map_err(|_| anyhow::anyhow!(full))?;
        Ok(Slot(active))
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// Whether this is a direct managed-client or agent channel file opener.
pub(super) fn is_opener(operation: &Operation) -> bool {
    opener(operation).is_some()
}

fn opener(operation: &Operation) -> Option<Opener> {
    let request = match operation {
        Operation::Client { request, .. } => match request.as_ref() {
            Operation::Channels { request } => request,
            _ => return None,
        },
        Operation::Agent {
            request: AgentRequest::Channels { request },
            ..
        } => request.as_ref(),
        _ => return None,
    };
    match request {
        ChannelRequest::BeginFile { .. } | ChannelRequest::ReadFile { .. } => {
            Some(Opener::Transfer)
        }
        ChannelRequest::FileStatus { .. } => Some(Opener::Status),
        _ => None,
    }
}

/// Opens one authenticated file transaction; `None` means this socket entered bulk mode.
pub(super) fn serve(
    registry: &Registry,
    stream: &UnixStream,
    operation: Operation,
    workers: &Workers,
    endpoint_live: &dyn Fn() -> bool,
    enter_stream: impl FnOnce(),
    track_receipt: &dyn Fn() -> Result<PendingResponse>,
) -> Result<Option<Payload>> {
    let _slot = workers.claim(opener(&operation).context("invalid file opener")?)?;
    match operation {
        Operation::Client { authority, request } => {
            let client = registry.file_client(&authority, &request, stream)?;
            let Operation::Channels { request } = *request else {
                bail!("invalid file opener");
            };
            registry.with_file_client(
                &client,
                &|| endpoint_live() && peer_connected(stream),
                |access| transfer(access, stream, request, enter_stream, track_receipt),
            )
        }
        Operation::Agent {
            launch_id,
            token,
            guard,
            request: AgentRequest::Channels { request },
        } => {
            let peer = authenticated_peer(stream)?;
            registry.with_file_agent(
                FileAgent {
                    launch_id: &launch_id,
                    token: &token,
                    guard,
                    peer: &peer,
                },
                &|| endpoint_live() && peer_connected(stream),
                |access| transfer(access, stream, *request, enter_stream, track_receipt),
            )
        }
        _ => bail!("invalid file opener"),
    }
}

fn transfer(
    access: &FileChannel<'_>,
    stream: &UnixStream,
    request: ChannelRequest,
    enter_stream: impl FnOnce(),
    track_receipt: &dyn Fn() -> Result<PendingResponse>,
) -> Result<Option<Payload>> {
    request.validate()?;
    match request {
        ChannelRequest::FileStatus { channel_id, key } => {
            let payload = match access.status(&channel_id, &key)? {
                FileUploadStatus::Missing => bulk::Admission::Missing.into_payload(),
                FileUploadStatus::Active => bulk::Admission::Active.into_payload(),
                FileUploadStatus::Ready(attachment) => uploaded(attachment),
            };
            Ok(Some(payload))
        }
        ChannelRequest::BeginFile {
            channel_id,
            key,
            spec,
        } => {
            enter_stream();
            let len = spec.byte_len;
            let check = |deadline| access.check_access(&channel_id, true, deadline);
            let authority = TransferAuthority::new(access.cancellation(), &check);
            let mut wire = TransferStream::new(stream, &authority, len)?;
            let mut upload = match access.begin(&channel_id, &key, spec)? {
                FileUploadStart::Ready(attachment) => return Ok(Some(uploaded(attachment))),
                FileUploadStart::Write(upload) => upload,
            };
            let deadline = wire.deadline;
            authority.confirm(deadline)?;
            if send_native(stream, Ok(bulk::Admission::Ready.into_payload())).is_ok()
                && let Ok(digest) = bulk::receive_for_storage(&mut wire, &mut upload, len)
            {
                let mut pending = None;
                let receipt = (|| {
                    // A complete FIN alone does not admit publication.
                    authority.confirm(deadline)?;
                    reject_queued_input(stream)?;
                    pending = Some(track_receipt()?);
                    access
                        .finish(upload, digest_str(&hex_digest(&digest)))
                        .map(uploaded)
                })();
                let _ = send_native(stream, receipt);
                drop(pending);
            }
            Ok(None)
        }
        ChannelRequest::ReadFile {
            channel_id,
            attachment_id,
        } => {
            enter_stream();
            let (attachment, mut file) = access.open_file(&channel_id, &attachment_id)?;
            let len = u64::from(attachment.byte_len);
            let expected: [u8; 64] = attachment
                .file
                .as_ref()
                .context("attachment has no streamed file")?
                .sha256
                .as_bytes()
                .try_into()
                .context("invalid attachment digest")?;
            let check = |deadline| access.check_access(&channel_id, false, deadline);
            let authority = TransferAuthority::new(access.cancellation(), &check);
            let mut wire = TransferStream::new(stream, &authority, len)?;
            let deadline = wire.deadline;
            authority.confirm(deadline)?;
            if send_native(
                stream,
                Ok(Payload::Channels(ChannelResponse::AttachmentResolved {
                    attachment,
                })),
            )
            .is_ok()
            {
                let _ = bulk::send(&mut file, &mut wire, len, |digest| {
                    ensure!(hex_digest(digest) == expected, "attachment digest mismatch");
                    authority.confirm(deadline)?;
                    reject_queued_input(stream)?;
                    Ok(())
                });
            }
            Ok(None)
        }
        _ => bail!("invalid file opener"),
    }
}

struct TransferAuthority<'a> {
    cancelled: &'a dyn Fn() -> bool,
    check: &'a dyn Fn(Instant) -> Result<()>,
    next_check: Cell<Instant>,
}

impl<'a> TransferAuthority<'a> {
    fn new(cancelled: &'a dyn Fn() -> bool, check: &'a dyn Fn(Instant) -> Result<()>) -> Self {
        Self {
            cancelled,
            check,
            next_check: Cell::new(Instant::now()),
        }
    }

    fn confirm(&self, deadline: Instant) -> Result<()> {
        ensure!(
            Instant::now() < deadline,
            io::Error::from(ErrorKind::TimedOut)
        );
        (self.check)(deadline)?;
        let checked = Instant::now();
        ensure!(checked < deadline, io::Error::from(ErrorKind::TimedOut));
        self.next_check.set(checked + RECHECK);
        Ok(())
    }
}

fn uploaded(attachment: AttachmentDescriptor) -> Payload {
    Payload::Channels(ChannelResponse::AttachmentResolved { attachment })
}

fn send_native(stream: &UnixStream, result: Result<Payload>) -> Result<()> {
    let mut codec = Codec::new();
    let bytes = codec.encode_response(&response(result, true))?;
    write_response(stream, bytes, Duration::from_secs(3), None)
}

fn hex_digest(digest: &[u8; 32]) -> [u8; 64] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = [0; 64];
    for (&byte, pair) in digest.iter().zip(output.chunks_exact_mut(2)) {
        pair[0] = HEX[usize::from(byte >> 4)];
        pair[1] = HEX[usize::from(byte & 0xf)];
    }
    output
}

fn digest_str(hex: &[u8; 64]) -> &str {
    std::str::from_utf8(hex).expect("hex digest is ASCII")
}

// FIN terminates the protocol. Do not wait for half-close (which cancels the
// SSH relay); reject any additional bytes already in the socket receive queue.
fn reject_queued_input(stream: &UnixStream) -> Result<()> {
    let mut byte = 0_u8;
    loop {
        let count = unsafe {
            libc::recv(
                stream.as_raw_fd(),
                (&mut byte as *mut u8).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        match count {
            0 => bail!("file transfer peer disconnected"),
            n if n > 0 => bail!("unexpected input after file protocol boundary"),
            _ => match io::Error::last_os_error() {
                error if error.kind() == ErrorKind::WouldBlock => return Ok(()),
                error if error.kind() == ErrorKind::Interrupted => continue,
                error => return Err(error.into()),
            },
        }
    }
}

struct TransferStream<'a> {
    stream: &'a UnixStream,
    authority: &'a TransferAuthority<'a>,
    deadline: Instant,
}

impl<'a> TransferStream<'a> {
    fn new(
        stream: &'a UnixStream,
        authority: &'a TransferAuthority<'a>,
        length: u64,
    ) -> Result<Self> {
        stream.set_read_timeout(Some(RECHECK))?;
        stream.set_write_timeout(Some(RECHECK))?;
        Ok(Self {
            stream,
            authority,
            deadline: Instant::now()
                + Duration::from_secs(
                    length.div_ceil(MIN_RATE_BYTES_PER_SECOND) + DEADLINE_GRACE_SECS,
                ),
        })
    }

    fn io(&self, mut operation: impl FnMut(&UnixStream) -> io::Result<usize>) -> io::Result<usize> {
        let deadline = (Instant::now() + IDLE).min(self.deadline);
        loop {
            if (self.authority.cancelled)() {
                return Err(ErrorKind::ConnectionAborted.into());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(ErrorKind::TimedOut.into());
            }
            if now >= self.authority.next_check.get() && self.authority.confirm(deadline).is_err() {
                return Err(ErrorKind::ConnectionAborted.into());
            }
            match operation(self.stream) {
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted
                    ) => {}
                result => return result,
            }
        }
    }
}

impl Read for TransferStream<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.io(|mut stream| stream.read(bytes))
    }
}

impl Write for TransferStream<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.io(|mut stream| stream.write(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::{AgentScope, ClientAuthority, channels::ChannelId};

    fn file_status() -> ChannelRequest {
        ChannelRequest::FileStatus {
            channel_id: ChannelId("channel".into()),
            key: "file-key".into(),
        }
    }

    fn client(request: Operation) -> Operation {
        Operation::Client {
            authority: ClientAuthority {
                client_id: "unregistered".into(),
                token: "invalid".into(),
            },
            request: Box::new(request),
        }
    }

    fn agent(request: AgentRequest) -> Operation {
        Operation::Agent {
            launch_id: "unknown".into(),
            token: "invalid".into(),
            guard: None,
            request,
        }
    }

    #[test]
    fn only_direct_client_and_agent_channel_operations_are_openers() {
        let naked = Operation::Channels {
            request: file_status(),
        };
        assert!(is_opener(&client(naked.clone())));
        assert!(is_opener(&agent(AgentRequest::Channels {
            request: Box::new(file_status()),
        })));
        assert!(!is_opener(&naked));
        assert!(!is_opener(&client(client(naked.clone()))));
        assert!(!is_opener(&agent(AgentRequest::Control {
            request: Box::new(naked),
            scope: AgentScope::Workspace,
            reply: Default::default(),
        })));
    }

    #[test]
    fn direct_opener_does_not_bypass_lease_authentication() {
        let root = tempfile::tempdir().unwrap();
        let registry = Registry::open(&root.path().join("state")).unwrap();
        let (server, _peer) = UnixStream::pair().unwrap();
        let workers = Workers::default();
        let request = file_status();
        assert!(
            registry
                .request(Request::new(Operation::Channels {
                    request: request.clone(),
                }))
                .is_err()
        );
        let error = serve(
            &registry,
            &server,
            client(Operation::Channels { request }),
            &workers,
            &|| true,
            || panic!("unregistered client entered bulk mode"),
            &|| panic!("unregistered client entered the response drain"),
        )
        .expect_err("unregistered client entered the file path");
        assert!(error.to_string().contains("unknown or detached client"));
    }

    #[test]
    fn opener_capacity_is_checked_before_authentication_and_status_has_its_own_slots() {
        let root = tempfile::tempdir().unwrap();
        let registry = Registry::open(&root.path().join("state")).unwrap();
        let (server, _peer) = UnixStream::pair().unwrap();
        let workers = Workers::default();
        let send = |request| {
            serve(
                &registry,
                &server,
                client(Operation::Channels { request }),
                &workers,
                &|| true,
                || panic!("unregistered client entered bulk mode"),
                &|| panic!("unregistered client entered the response drain"),
            )
            .expect_err("unregistered client entered the file path")
            .to_string()
        };
        let read = || ChannelRequest::ReadFile {
            channel_id: ChannelId("channel".into()),
            attachment_id: bkpr_protocol::channels::AttachmentId("attachment".into()),
        };
        let transfers =
            std::array::from_fn::<_, WORKERS, _>(|_| workers.claim(Opener::Transfer).unwrap());
        assert_eq!(send(read()), "session file transfer capacity exhausted");
        assert_eq!(send(file_status()), "unknown or detached client");
        let status =
            std::array::from_fn::<_, WORKERS, _>(|_| workers.claim(Opener::Status).unwrap());
        assert_eq!(
            send(file_status()),
            "session file status capacity exhausted"
        );
        drop(transfers);
        assert_eq!(send(read()), "unknown or detached client");
        assert_eq!(
            send(file_status()),
            "session file status capacity exhausted"
        );
        drop(status);
        assert_eq!(send(file_status()), "unknown or detached client");
    }

    #[test]
    fn fin_requires_no_queued_bytes_but_does_not_wait_for_eof() {
        let (server, mut client) = UnixStream::pair().unwrap();
        assert!(reject_queued_input(&server).is_ok());
        client.write_all(b"extra").unwrap();
        assert!(reject_queued_input(&server).is_err());
        let mut remaining = [0; 5];
        (&server).read_exact(&mut remaining).unwrap();
        assert_eq!(&remaining, b"extra");
        client.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(reject_queued_input(&server).is_err());
    }

    #[test]
    fn transfer_checks_cancellation_before_consuming_queued_bytes() {
        let (server, mut client) = UnixStream::pair().unwrap();
        let cancelled = AtomicBool::new(false);
        let check_cancel = || cancelled.load(Ordering::Acquire);
        let authority = TransferAuthority::new(&check_cancel, &|_| Ok(()));
        let mut wire = TransferStream::new(&server, &authority, 2).unwrap();
        client.write_all(b"a").unwrap();
        let mut byte = [0];
        wire.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"a");
        client.write_all(b"b").unwrap();
        cancelled.store(true, Ordering::Release);
        assert_eq!(
            wire.read(&mut byte).unwrap_err().kind(),
            ErrorKind::ConnectionAborted
        );
        assert_eq!(
            wire.write(b"c").unwrap_err().kind(),
            ErrorKind::ConnectionAborted
        );
    }

    #[test]
    fn total_deadline_rejects_buffered_progress_and_post_fin_admission_rejects_shutdown() {
        let (server, mut client) = UnixStream::pair().unwrap();
        let authority = TransferAuthority::new(&|| false, &|_| Ok(()));
        let mut wire = TransferStream::new(&server, &authority, 2).unwrap();
        client.write_all(b"a").unwrap();
        wire.read_exact(&mut [0]).unwrap();
        client.write_all(b"b").unwrap();
        wire.deadline = Instant::now();
        assert_eq!(wire.read(&mut [0]).unwrap_err().kind(), ErrorKind::TimedOut);

        let responses = Arc::new(ResponseDrain::default());
        assert!(PendingResponse::track_live(&responses, &|| false).is_err());
        assert_eq!(*responses.pending.lock().unwrap(), 0);
    }
}
