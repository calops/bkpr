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
    cell::OnceCell,
    io::{IoSlice, IoSliceMut, Read, Write},
    mem::MaybeUninit,
    os::{fd::AsFd, unix::net::UnixStream},
    path::Path,
};
use tokio_util::sync::CancellationToken;

/// Launch-private relay method; never exposed in the public MCP tool catalog.
pub(in crate::harness) const METHOD: &str = "channel_file_admission";

/// Decode the typed operation without accepting paths, extra fields or relay credentials.
pub(in crate::harness) fn parse(request: &Value, secret: &str) -> Result<ChannelRequest> {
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
    let public = |text: &str| !text.contains(secret);
    ensure!(
        match &admission.operation {
            ChannelRequest::BeginFile {
                channel_id,
                key,
                spec,
            } =>
                public(channel_id.as_ref())
                    && public(key)
                    && public(&spec.display_name)
                    && public(&spec.mime_type)
                    && spec.alt_text.as_deref().is_none_or(public),
            ChannelRequest::FileStatus { channel_id, key } => {
                public(channel_id.as_ref()) && public(key)
            }
            ChannelRequest::ResolveAttachment {
                channel_id,
                attachment_id,
            } => public(channel_id.as_ref()) && public(attachment_id.as_ref()),
            _ => true, // ReplyKind rejects operations outside file admission.
        },
        "channel attachment metadata contains a private capability"
    );
    Ok(admission.operation)
}

/// Follow a ready reply with a data socket handoff and retain the control socket
/// in the caller's lease until the transfer (including the FIN receipt) returns.
pub(in crate::harness) fn connect(
    socket: &Path,
    token: &str,
    request: ChannelRequest,
    cancel: &CancellationToken,
    upload_lease: &OnceCell<UnixStream>,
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
    if let Some(admitted) = admitted {
        upload_lease
            .set(relay)
            .map_err(|_| anyhow::anyhow!("duplicate relay upload admission"))?;
        Ok((admitted, payload))
    } else {
        Ok((relay, payload))
    }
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
    use bkpr_protocol::channels::{AttachmentFileSpec, AttachmentId, ChannelId};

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
    fn file_admission_rejects_relay_credentials_in_metadata() {
        let secret = "launch-private";
        for (key, display_name, mime_type, alt_text) in [
            ("launch-private-key", "sample.txt", "text/plain", None),
            ("transfer", "launch-private.txt", "text/plain", None),
            ("transfer", "sample.txt", "text/launch-private", None),
            (
                "transfer",
                "sample.txt",
                "text/plain",
                Some("launch-private alt text"),
            ),
        ] {
            let request = ChannelRequest::BeginFile {
                channel_id: ChannelId("channel".into()),
                key: key.into(),
                spec: AttachmentFileSpec {
                    display_name: display_name.into(),
                    mime_type: mime_type.into(),
                    byte_len: 0,
                    download_only: false,
                    alt_text: alt_text.map(str::to_owned),
                },
            };
            let error = parse(&json!({"method":METHOD,"operation":request}), secret).unwrap_err();
            assert_eq!(
                error.to_string(),
                "channel attachment metadata contains a private capability"
            );
        }
    }

    #[test]
    fn cancel_during_handoff_closes_the_control_socket_without_waiting_for_a_descriptor()
    -> Result<()> {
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
            let caller =
                scope.spawn(|| connect(&path, "private", request, &cancel, &OnceCell::new()));
            let (mut control, _) = listener.accept()?;
            control.set_read_timeout(Some(Duration::from_secs(3)))?;
            control.set_write_timeout(Some(Duration::from_secs(3)))?;
            let mut frame = Vec::new();
            BufReader::new(&control)
                .take(1024)
                .read_until(b'\n', &mut frame)?;
            assert!(frame.ends_with(b"\n"));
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
}
