//! The Codex supervisor authenticates admission; only the calling MCP process opens files.
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{
    Payload, bulk,
    channels::{ChannelRequest, ChannelResponse},
};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{IoSlice, IoSliceMut, Read, Write},
    mem::MaybeUninit,
    os::{fd::AsFd, unix::net::UnixStream},
    path::Path,
};
use tokio_util::sync::CancellationToken;

/// Launch-private relay method; never exposed in the public MCP tool catalog.
pub(in crate::harness) const METHOD: &str = "channel_file_admission";

/// Decode the typed operation without accepting paths or ad hoc control fields.
pub(in crate::harness) fn parse(request: &Value) -> Result<ChannelRequest> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Admission {
        method: String,
        operation: ChannelRequest,
    }
    let admission = Admission::deserialize(request)?;
    ensure!(
        admission.method == METHOD,
        "not a channel file admission operation"
    );
    Ok(admission.operation)
}

/// Return the authenticated admission reply and, only for a new upload, its data socket.
pub(super) fn connect(
    socket: &Path,
    token: &str,
    request: ChannelRequest,
    cancel: &CancellationToken,
) -> Result<(UnixStream, Payload)> {
    let kind = ReplyKind::for_request(&request)?;
    let mut relay =
        super::super::connect_private_socket(socket).context("connect launch-local file relay")?;
    let (admitted, payload) =
        bkpr_client::channel_files::with_cancellable_stream(&mut relay, cancel, |stream| {
            let value =
                super::relay_request(stream, token, &json!({"method":METHOD,"operation":request}))?;
            if matches!(kind, ReplyKind::Begin)
                && bulk::Admission::parse(&value) == Some(bulk::Admission::Ready)
            {
                // A newline reader may read ahead. Acknowledge the JSON reply before the sender emits SCM_RIGHTS.
                stream.write_all(b"+")?;
                return Ok((Some(receive_stream(stream)?), Payload::Control(value)));
            }
            let payload = if value.get("kind").is_some() {
                Payload::Channels(
                    serde_json::from_value(value)
                        .context("invalid channel file admission reply")?,
                )
            } else {
                Payload::Control(value)
            };
            Ok((None, payload))
        })?;
    Ok((admitted.unwrap_or(relay), payload))
}

/// Expected response to a permitted, metadata-only admission request.
pub(in crate::harness) enum ReplyKind {
    Begin,
    Status,
    Resolve,
}

impl ReplyKind {
    /// Reject operations that would read files or change unrelated channel or launch state.
    pub(in crate::harness) fn for_request(request: &ChannelRequest) -> Result<Self> {
        match request {
            ChannelRequest::BeginFile { .. } => Ok(Self::Begin),
            ChannelRequest::FileStatus { .. } => Ok(Self::Status),
            ChannelRequest::ResolveAttachment { .. } => Ok(Self::Resolve),
            _ => bail!("the relay cannot open a path or fetch file contents for the caller"),
        }
    }

    /// Extract metadata and indicate whether the caller needs the admitted upload socket.
    pub(in crate::harness) fn reply(self, payload: Payload) -> Result<(Value, bool)> {
        match (self, payload) {
            (Self::Begin, Payload::Control(value))
                if bulk::Admission::parse(&value) == Some(bulk::Admission::Ready) =>
            {
                Ok((value, true))
            }
            (Self::Status, Payload::Control(value))
                if matches!(
                    bulk::Admission::parse(&value),
                    Some(bulk::Admission::Missing | bulk::Admission::Active)
                ) =>
            {
                Ok((value, false))
            }
            (_, Payload::Channels(reply @ ChannelResponse::AttachmentResolved { .. })) => {
                Ok((serde_json::to_value(reply)?, false))
            }
            _ => bail!("unexpected channel file admission reply"),
        }
    }
}

/// After the caller acknowledges the control frame, recheck its identity and pass the data socket.
pub(in crate::harness) fn pass_stream(
    mut relay: &UnixStream,
    admitted: &UnixStream,
    validate: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let mut ack = [0];
    relay.read_exact(&mut ack)?;
    ensure!(ack == *b"+", "invalid stream handoff acknowledgement");
    validate()?;
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    let fds = [admitted.as_fd()];
    ensure!(
        control.push(SendAncillaryMessage::ScmRights(&fds)),
        "cannot encode admitted descriptor"
    );
    ensure!(
        sendmsg(
            relay,
            &[IoSlice::new(b"F")],
            &mut control,
            SendFlags::empty()
        )? == 1,
        "stream handoff incomplete"
    );
    Ok(())
}

fn receive_stream(relay: &UnixStream) -> Result<UnixStream> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let mut marker = [0];
    #[cfg(target_os = "linux")]
    let flags = RecvFlags::CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = RecvFlags::empty();
    let receipt = recvmsg(
        relay,
        &mut [IoSliceMut::new(&mut marker)],
        &mut control,
        flags,
    )?;
    ensure!(
        receipt.bytes == 1 && marker == *b"F" && !receipt.flags.contains(ReturnFlags::CTRUNC),
        "invalid stream handoff"
    );
    let mut messages = control.drain();
    let Some(RecvAncillaryMessage::ScmRights(mut rights)) = messages.next() else {
        bail!("stream handoff omitted descriptor")
    };
    let fd = rights.next().context("stream handoff omitted descriptor")?;
    ensure!(
        rights.next().is_none() && messages.next().is_none(),
        "unexpected descriptor in stream handoff"
    );
    #[cfg(not(target_os = "linux"))]
    rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
    Ok(UnixStream::from(fd))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::channels::{AttachmentId, ChannelId};

    #[test]
    fn file_admission_rejects_content_reads_and_unrelated_mutations() {
        for request in [
            ChannelRequest::GetAttachment {
                channel_id: ChannelId("channel".into()),
                attachment_id: AttachmentId("attachment".into()),
            },
            ChannelRequest::MarkRead {
                channel_id: ChannelId("channel".into()),
                through: 7,
            },
        ] {
            assert!(ReplyKind::for_request(&request).is_err());
        }
    }

    #[test]
    fn cancel_during_handoff_closes_the_control_socket_without_waiting_for_a_descriptor()
    -> Result<()> {
        use bkpr_protocol::channels::AttachmentFileSpec;
        use std::{
            io::{BufRead, BufReader},
            os::unix::net::UnixListener,
            time::Duration,
        };

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("relay");
        let listener = UnixListener::bind(&path)?;
        let cancel = CancellationToken::new();
        let request = ChannelRequest::BeginFile {
            channel_id: ChannelId("channel".into()),
            key: "transfer".into(),
            spec: AttachmentFileSpec {
                display_name: "sample.txt".into(),
                mime_type: "text/plain".into(),
                byte_len: 0,
                download_only: false,
                alt_text: None,
            },
        };
        std::thread::scope(|scope| -> Result<()> {
            let caller = scope.spawn(|| connect(&path, "private", request, &cancel));
            let (mut control, _) = listener.accept()?;
            control.set_read_timeout(Some(Duration::from_secs(3)))?;
            BufReader::new(&control).read_until(b'\n', &mut Vec::new())?;
            control.write_all(b"{\"result\":{\"ready\":true}}\n")?;
            let mut byte = [0];
            control.read_exact(&mut byte)?;
            assert_eq!(byte, *b"+");
            cancel.cancel();
            assert_eq!(control.read(&mut byte)?, 0);
            assert!(caller.join().unwrap().is_err());
            Ok(())
        })
    }

    #[test]
    fn caller_writes_on_admitted_stream_not_on_the_control_connection() {
        let (mut caller, relay) = UnixStream::pair().unwrap();
        let (admitted, mut endpoint) = UnixStream::pair().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| pass_stream(&relay, &admitted, || Ok(())).unwrap());
            caller.write_all(b"+").unwrap();
            let mut stream = receive_stream(&caller).unwrap();
            stream.write_all(b"payload").unwrap();
            let mut bytes = [0; 7];
            endpoint.read_exact(&mut bytes).unwrap();
            assert_eq!(&bytes, b"payload");
        });
    }
}
