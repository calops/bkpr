use super::{
    AuthorityChanged, Config, HostPin, MAX_ACK, MAX_METADATA, NativeClient, PreparedNative,
    SessionFence, UserIdentity, control_payload, exchange, native_payload,
    observer::watch_registered, prepare, read_native_response, validate_identity,
};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{
    Operation, Payload, RequestFailure, RequestOutcome, Response, SessionInfo, bulk,
    channels::{
        AttachmentDescriptor, AttachmentFileSpec, AttachmentId, AttachmentMediaType,
        AttachmentReference, ChannelChangeKind, ChannelCursor, ChannelId, ChannelMessage,
        ChannelPost, ChannelRequest, ChannelResponse, ChannelSubscriptionStatus, ChannelSummary,
        MAX_ATTACHMENTS, MAX_PAGE_LIMIT, MAX_THUMBNAIL_BYTES, MAX_THUMBNAIL_DIMENSION, MAX_WAIT_MS,
        MessageId, ParticipantKind, PostIntent,
    },
};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    future::Future,
    io::{Read, Seek as _},
    path::Path,
    time::Duration,
};
use tokio::io::AsyncWriteExt;
use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};

pub use bkpr_protocol::channels::{ChannelAttachmentSpan, MAX_POST_BYTES};

const CHANNEL_PAGE_LIMIT: u16 = 32;
const SPAN_SUPPORT_PAGE_LIMIT: u16 = 1;
const CHANNEL_WATCH_IO_TIMEOUT: Duration = Duration::from_secs(10);

/// One channel in a selected workspace; only its opaque ID selects history.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChannelEntry {
    /// Exact owning workspace ID.
    pub workspace_id: String,
    /// Exact channel ID in the selected session.
    pub id: ChannelId,
    /// Display name, not a selector.
    pub name: String,
    /// Whether this is a direct channel.
    pub direct: bool,
    /// Whether this channel supports user posts. Live workspace and client admission are rechecked on send.
    pub can_post: bool,
}

/// A bounded page of channels ordered by opaque ID.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChannelPage {
    /// Channels in the requested workspace only.
    pub channels: Vec<ChannelEntry>,
    /// Exclusive continuation for another page in the same workspace.
    pub next_after: Option<ChannelId>,
}

/// Which retained posts to read in one channel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HistoryBound {
    /// Read the newest page.
    Latest,
    /// Read older posts, excluding this nonzero post sequence and newer posts.
    Before(u64),
    /// Read newer posts, excluding this post sequence and older posts.
    After(u64),
}

/// Display data for one retained post, without host paths or attachment contents.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MessageEntry {
    /// Author display name recorded at commit time.
    pub author: String,
    /// Exact original UTF-8 body.
    pub text: String,
    /// Monotonic post sequence within the channel.
    pub sequence: u64,
    /// Presentation metadata recorded with the post.
    pub presentation: MessagePresentation,
    /// Attachment metadata safe to display, with no host-local paths.
    pub attachments: Vec<MessageAttachment>,
    /// Exact committed byte ranges in `text`; these do not grant attachment access.
    pub attachment_spans: Vec<ChannelAttachmentSpan>,
}

/// Independent message attributes: a report or question may also be a reply.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MessagePresentation {
    /// Immutable identity of a retained post.
    pub id: Option<MessageId>,
    /// Backend commit time in Unix milliseconds.
    pub posted_at_ms: Option<u64>,
    /// Author-selected attention intent.
    pub intent: PostIntent,
    /// Same-channel target, independent of whether it is still retained.
    pub reply_to: Option<MessageId>,
    /// Whether the author provided a context link.
    pub has_source: bool,
    /// Whether the daemon attributed the post to a Coordinator tenure.
    pub coordinator: bool,
}

/// An immutable attachment in the displayed post's channel.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MessageAttachment {
    /// Channel-scoped ID, not a local file path.
    pub id: AttachmentId,
    /// Numbered reference at this attachment's committed slot.
    pub reference: AttachmentReference,
    /// Original UTF-8 display name, or a label for a legacy image.
    pub name: String,
    /// Optional description from the sender.
    pub description: Option<String>,
    /// Original media type, with `image/png` for legacy inline PNGs.
    pub mime_type: String,
    /// Exact stored byte count.
    pub byte_len: u32,
    /// Whether Bkpr supports a bounded thumbnail for this attachment.
    pub previewable: bool,
}

/// One bounded history snapshot; obtaining it does not mark the channel read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HistoryPage {
    /// Retained posts in ascending sequence order, even when paging backwards.
    pub messages: Vec<MessageEntry>,
    /// Exclusive bound for the next older page, if any.
    pub next_before: Option<u64>,
    /// Exclusive bound for the next newer page, if any.
    pub next_after: Option<u64>,
    /// Change position in the same snapshot, distinct from a post or read position.
    pub cursor: ChannelCursor,
}

/// Read-only updates from one selected channel's foreground watch.
#[derive(Debug)]
pub enum ChannelUpdate {
    /// Replace the current history window with a fresh latest page.
    Snapshot(HistoryPage),
    /// Newly observed posts in ascending sequence order, with no repeats.
    Appended(HistoryPage),
    /// The daemon ended this subscription after any final history updates.
    Closed,
}

/// Observe one exact channel over pinned SSH without opening a pane or marking it read.
///
/// Pass the catalog's exact runtime identity, a channel selected in that session,
/// and a dedicated `mpsc::channel(1)`. The first update is a snapshot; catch-up
/// appends only unseen posts, or replaces the history window after a gap.
/// A true stop signal, a dropped stop sender or a closed update receiver
/// requests bounded detach. Dropping the future immediately closes its socket.
/// A transport error ends the watch without reconnecting.
pub async fn watch_channel(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    selected: &ChannelEntry,
    stop: watch::Receiver<bool>,
    updates: mpsc::Sender<ChannelUpdate>,
) -> Result<()> {
    ensure!(
        updates.max_capacity() == 1,
        "channel update queue capacity must be one"
    );
    if *stop.borrow() || stop.has_changed().is_err() || updates.is_closed() {
        return Ok(());
    }
    let prepared = prepare_channel_session(config, pin, session)?;
    watch_registered(config, identity, prepared, stop, &updates, async |client| {
        observe_channel(client, &selected.id, &updates).await
    })
    .await
}

/// The durable outcome of one post attempt. Never automatically replay `Unknown`.
#[derive(Debug)]
pub enum PostOutcome {
    /// A matching daemon receipt supplies the canonical sequence and author.
    Accepted(MessageEntry),
    /// The attempt is known not to have posted.
    Rejected(String),
    /// The selected authority is no longer available and this attempt did not post.
    AuthorityChanged(String),
    /// The channel is read-only and this attempt did not post.
    CannotPost(String),
    /// No authoritative receipt was obtained after dispatch became possible.
    Unknown(String),
}

/// Generate a key for one user post or file upload. Store it with the original scope and payload.
///
/// Returns an error if the operating system cannot provide secure random bytes.
pub fn new_post_key() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("generating post key: {error}"))?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

/// Submit one user post, with optional resolved attachments, to the selected live workspace channel.
///
/// The caller retains the key bound to the original text, attachments, spans and selection.
/// A peer that confirms legacy support receives the original text and attachments without
/// spans. The deadline and `cancelled` both cover connection through detach; a validated
/// receipt still counts if cleanup fails or is cancelled. Cancellation closes
/// the socket and reports ambiguity only if dispatch could have begun. Dropping
/// the entire future forfeits its outcome. No post is automatically replayed.
#[allow(clippy::too_many_arguments)]
pub async fn post_channel(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    selected: &ChannelEntry,
    text: String,
    attachments: Vec<AttachmentDescriptor>,
    attachment_spans: Vec<ChannelAttachmentSpan>,
    idempotency_key: String,
    deadline: Duration,
    cancelled: impl Future<Output = ()>,
) -> PostOutcome {
    if !selected.can_post || selected.direct {
        return PostOutcome::CannotPost("selected channel is read-only".to_owned());
    }
    settle_post(cancelled, async |progress| {
        validate_identity(&selected.workspace_id, "workspace ID")?;
        ensure!(
            attachments.len() <= MAX_ATTACHMENTS,
            "too many attachments for one post"
        );
        let attachment_ids = attachments
            .iter()
            .map(|attachment| attachment.id.clone())
            .collect::<Vec<_>>();
        let mut request = ChannelRequest::PostUser {
            channel_id: selected.id.clone(),
            post: ChannelPost {
                attachment_spans,
                idempotency_key,
                text,
                intent: Default::default(),
                mentions: Vec::new(),
                reply_to: None,
                attachments: attachment_ids,
                mention_spans: Vec::new(),
                source: None,
                acknowledge_reply: false,
            },
            bindings: Vec::new(),
        };
        request.validate()?;
        let prepared = prepare_channel_session(config, pin, session)?;
        timeout(
            deadline,
            exchange(config, identity, prepared, None, async |client, _| {
                if !verify_post_scope(client, selected).await? {
                    *progress = PostProgress::Resolved(PostOutcome::CannotPost(
                        "selected channel is now read-only".to_owned(),
                    ));
                    return Ok(());
                }
                let ChannelRequest::PostUser { post, .. } = &mut request else {
                    unreachable!();
                };
                if !post.attachment_spans.is_empty() {
                    let operation = history_operation(
                        &selected.id,
                        HistoryBound::Latest,
                        SPAN_SUPPORT_PAGE_LIMIT,
                    );
                    let response = post_preflight(client, &operation).await?;
                    if !post_span_support(response, &selected.id)? {
                        post.attachment_spans.clear();
                    }
                }
                let operation = Operation::Channels { request };
                let response = client
                    .request_response(&operation, MAX_ACK, || {
                        *progress = PostProgress::Dispatched;
                        Ok(())
                    })
                    .await?;
                let Operation::Channels {
                    request: ChannelRequest::PostUser { post, .. },
                } = operation
                else {
                    unreachable!();
                };
                *progress = PostProgress::Resolved(post_outcome(
                    response,
                    &selected.id,
                    post.text,
                    &attachments,
                    post.attachment_spans,
                ));
                Ok(())
            }),
        )
        .await
        .context("foreground SSH post deadline expired")??;
        Ok(())
    })
    .await
}

/// Upload one local file into the selected channel over the authenticated bulk path.
///
/// The caller keeps the idempotency key and owns any retry decision. Cancellation or
/// deadline expiry closes the exchange; a missing final receipt never authorizes replay.
#[allow(clippy::too_many_arguments)]
pub async fn upload_channel_file(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    selected: &ChannelEntry,
    source: &Path,
    display_name: &str,
    mime_type: &str,
    idempotency_key: String,
    deadline: Duration,
    cancelled: impl Future<Output = ()>,
) -> Result<AttachmentDescriptor> {
    if !selected.can_post || selected.direct {
        bail!("selected channel is read-only");
    }
    let mut file =
        File::open(source).with_context(|| format!("opening attachment {}", source.display()))?;
    let metadata = file.metadata().context("reading attachment metadata")?;
    ensure!(
        metadata.is_file(),
        "selected attachment is not a regular file"
    );
    let spec = AttachmentFileSpec {
        display_name: display_name.to_owned(),
        mime_type: mime_type.to_owned(),
        byte_len: metadata.len(),
        download_only: false,
        alt_text: None,
    };
    spec.validate()?;
    let prepared = prepare_channel_session(config, pin, session)?;
    let mut verified = None;
    let outcome = {
        let verified = &mut verified;
        tokio::select! {
            biased;
            _ = cancelled => Err(anyhow::anyhow!("foreground SSH upload cancelled")),
            result = timeout(deadline, exchange(config, identity, prepared, None, async |client, _| {
                if !verify_post_scope(client, selected).await? {
                    bail!("selected channel is now read-only");
                }
                let operation = Operation::Channels {
                    request: ChannelRequest::BeginFile {
                        channel_id: selected.id.clone(),
                        key: idempotency_key.clone(),
                        spec: spec.clone(),
                    },
                };
                let (mut stream, response) =
                    client.request_admission(&operation, MAX_ACK).await?;
                let payload = upload_payload(response)?;
                let attachment = match payload {
                    Payload::Channels(ChannelResponse::AttachmentResolved { attachment }) => {
                        let digest = digest_file(&mut file)?;
                        verify_uploaded(attachment, session, &spec, &digest)?
                    }
                    Payload::Control(value) => {
                        match bulk::Admission::parse(&value) {
                            Some(bulk::Admission::Ready) => {}
                            Some(bulk::Admission::Active) => {
                                bail!("upload key already has an active transfer")
                            }
                            Some(bulk::Admission::Missing) => {
                                bail!("upload key was not admitted")
                            }
                            None => bail!("unexpected upload admission reply"),
                        }
                        let digest =
                            send_bulk_file(&mut file, &mut stream, spec.byte_len).await?;
                        let response = read_native_response(&mut stream, MAX_ACK).await?;
                        let payload = upload_payload(response)?;
                        let Payload::Channels(ChannelResponse::AttachmentResolved { attachment }) =
                            payload
                        else {
                            bail!("upload omitted its finalized attachment receipt");
                        };
                        verify_uploaded(attachment, session, &spec, &digest)?
                    }
                    _ => bail!("unexpected upload admission response"),
                };
                *verified = Some(attachment);
                Ok(())
            })) => match result {
                Ok(result) => result.map(|_| ()),
                Err(_) => Err(anyhow::anyhow!("foreground SSH upload deadline expired")),
            },
        }
    };
    if let Some(attachment) = verified {
        return Ok(attachment);
    }
    outcome?;
    bail!("upload completed without a finalized attachment")
}

fn upload_payload(response: Response) -> Result<Payload> {
    if !response.ok {
        let error = anyhow::anyhow!(
            "native upload failed: {:?}",
            response.error.as_deref().unwrap_or("no diagnostic")
        );
        return Err(
            if matches!(
                response.failure,
                Some(RequestFailure::SessionClosing { .. })
            ) {
                error.context(AuthorityChanged("native upload authority ended"))
            } else {
                error
            },
        );
    }
    ensure!(
        response.error.is_none() && response.failure.is_none(),
        "contradictory native upload success receipt"
    );
    response
        .result
        .context("native upload response omitted its payload")
}

async fn send_bulk_file<R: Read, W: tokio::io::AsyncWrite + Unpin>(
    file: &mut R,
    stream: &mut W,
    length: u64,
) -> Result<[u8; 32]> {
    let mut framing = bulk::SendFraming::new(length)?;
    let mut buffer = vec![0; (length.min(bulk::CHUNK_BYTES as u64) as usize).max(1)];
    while framing.remaining() > 0 {
        let count = framing.remaining().min(bulk::CHUNK_BYTES as u64) as usize;
        file.read_exact(&mut buffer[..count])
            .context("reading bulk upload source")?;
        let header = framing.chunk_header(&buffer[..count])?;
        stream
            .write_all(&header)
            .await
            .context("writing bulk upload header")?;
        stream
            .write_all(&buffer[..count])
            .await
            .context("writing bulk upload chunk")?;
    }
    let mut extra = [0u8; 1];
    loop {
        match file.read(&mut extra) {
            Ok(0) => break,
            Ok(_) => bail!("bulk upload source contains more bytes than declared"),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error).context("checking bulk upload source EOF"),
        }
    }
    let fin = framing.finish()?;
    stream
        .write_all(&fin.encode())
        .await
        .context("writing bulk upload FIN")?;
    stream.flush().await.context("flushing bulk upload")?;
    Ok(*fin.digest())
}

fn digest_file(file: &mut File) -> Result<[u8; 32]> {
    file.rewind().context("rewinding attachment for digest")?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).context("hashing attachment")?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Ok(hash.finalize().into())
}

fn hex_digest(digest: &[u8; 32]) -> String {
    let mut value = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(value, "{byte:02x}");
    }
    value
}

fn verify_uploaded(
    attachment: AttachmentDescriptor,
    session: &SessionInfo,
    spec: &AttachmentFileSpec,
    digest: &[u8; 32],
) -> Result<AttachmentDescriptor> {
    let file = attachment
        .file
        .as_ref()
        .context("uploaded attachment omitted file metadata")?;
    file.validate()?;
    ensure!(
        attachment.media_type == AttachmentMediaType::File
            && attachment.alt_text == spec.alt_text
            && u64::from(attachment.byte_len) == spec.byte_len
            && file.session_id == session.session_id
            && file.display_name == spec.display_name
            && file.mime_type == spec.mime_type
            && !file.download_only
            && file.sha256 == hex_digest(digest),
        "finalized upload does not match the selected file"
    );
    Ok(attachment)
}

enum PostProgress {
    BeforeDispatch,
    Dispatched,
    Resolved(PostOutcome),
}

async fn settle_post(
    cancelled: impl Future<Output = ()>,
    exchange: impl AsyncFnOnce(&mut PostProgress) -> Result<()>,
) -> PostOutcome {
    let mut progress = PostProgress::BeforeDispatch;
    let result = tokio::select! {
        biased;
        _ = cancelled => Err(anyhow::anyhow!("foreground SSH post cancelled")),
        result = exchange(&mut progress) => result,
    };
    progress.finish(result)
}

impl PostProgress {
    fn finish(self, result: Result<()>) -> PostOutcome {
        match self {
            Self::Resolved(outcome) => outcome,
            Self::BeforeDispatch => {
                let error = result.expect_err("the post exchange completed without a receipt");
                if error.is::<AuthorityChanged>() {
                    PostOutcome::AuthorityChanged(format!("{error:#}"))
                } else {
                    PostOutcome::Rejected(format!("{error:#}"))
                }
            }
            Self::Dispatched => {
                let error = result.expect_err("the post exchange completed without a receipt");
                PostOutcome::Unknown(format!("{error:#}"))
            }
        }
    }
}

fn post_outcome(
    response: Response,
    channel_id: &ChannelId,
    text: String,
    attachments: &[AttachmentDescriptor],
    attachment_spans: Vec<ChannelAttachmentSpan>,
) -> PostOutcome {
    if !response.ok && response.result.is_none() {
        let diagnostic = response
            .error
            .unwrap_or_else(|| "native post failed".to_owned());
        return match response.failure {
            Some(RequestFailure::SessionClosing {
                outcome: RequestOutcome::NotDispatched,
            }) => PostOutcome::AuthorityChanged(diagnostic),
            Some(RequestFailure::Busy { .. }) => PostOutcome::Rejected(diagnostic),
            // An untyped error can itself be the daemon's fallback after a committed reply
            // failed to encode. It doesn't prove that nothing posted.
            _ => PostOutcome::Unknown(diagnostic),
        };
    }
    if let Ok(Payload::Channels(ChannelResponse::Posted {
        channel_id: Some(actual),
        message,
        ..
    })) = native_payload(response)
        && &actual == channel_id
        && message.author.kind == ParticipantKind::User
        && message.sequence != 0
        && message.attachments.len() == attachments.len()
        && message
            .attachments
            .iter()
            .zip(attachments)
            .all(|(posted, expected)| posted == &expected.id)
        && message.intent == Default::default()
        && match (&message.coordinator_addressee, message.mentions.as_slice()) {
            (None, []) => true,
            (Some(holder), [id]) => {
                holder.kind == ParticipantKind::Agent && &holder.id == id && !id.as_ref().is_empty()
            }
            _ => false,
        }
        && message.mention_spans.is_empty()
        && message.reply_to.is_none()
        && message.source.is_none()
    {
        return PostOutcome::Accepted(MessageEntry {
            author: message.author.display_name,
            text,
            attachment_spans,
            sequence: message.sequence,
            presentation: MessagePresentation {
                id: Some(message.id),
                posted_at_ms: Some(message.posted_at_ms),
                ..MessagePresentation::default()
            },
            attachments: attachments
                .iter()
                .enumerate()
                .map(|(slot, attachment)| MessageAttachment {
                    id: attachment.id.clone(),
                    reference: attachment.reference(slot),
                    name: attachment
                        .file
                        .as_ref()
                        .map_or_else(|| "PNG image".to_owned(), |file| file.display_name.clone()),
                    description: attachment.alt_text.clone(),
                    mime_type: attachment
                        .file
                        .as_ref()
                        .map_or_else(|| "image/png".to_owned(), |file| file.mime_type.clone()),
                    byte_len: attachment.byte_len,
                    previewable: attachment.may_have_thumbnail(),
                })
                .collect(),
        });
    }
    PostOutcome::Unknown("unconfirmed native post receipt".to_owned())
}

async fn verify_post_scope(client: &mut NativeClient<'_>, selected: &ChannelEntry) -> Result<bool> {
    let registry = control_payload(post_preflight(client, &Operation::Inspect).await?)?;
    let workspaces = registry
        .get("registry")
        .and_then(|registry| registry.get("workspaces"))
        .and_then(serde_json::Value::as_array)
        .context("native registry omitted workspaces")?;
    ensure!(
        workspaces.iter().any(|workspace| {
            workspace.get("id").and_then(serde_json::Value::as_str)
                == Some(selected.workspace_id.as_str())
        }),
        AuthorityChanged("selected workspace is not open")
    );

    let mut after = None;
    loop {
        let operation = channel_list(&selected.workspace_id, after);
        let response = channel_payload(post_preflight(client, &operation).await?)?;
        let (channels, next_after) =
            checked_channel_list(response, &selected.workspace_id, list_after(&operation))?;
        match channels.binary_search_by(|channel| channel.id.cmp(&selected.id)) {
            Ok(index) => return Ok(user_can_post(&channels[index])),
            Err(index) if index < channels.len() => break,
            _ => {}
        }
        after = next_after;
        if after.is_none() {
            break;
        }
    }
    Err(AuthorityChanged("selected channel is no longer in the selected workspace").into())
}

async fn post_preflight(client: &mut NativeClient<'_>, operation: &Operation) -> Result<Payload> {
    let response = client
        .request_response(operation, MAX_METADATA, || Ok(()))
        .await?;
    post_preflight_payload(response)
}

fn post_preflight_payload(response: Response) -> Result<Payload> {
    // A generic read failure is not proof of authority loss.
    if !response.ok && response.result.is_none() {
        ensure!(
            !matches!(
                response.failure,
                Some(RequestFailure::SessionClosing { .. })
            ),
            AuthorityChanged("selected session is closing")
        );
        bail!(
            "native post preflight failed: {}",
            response.error.as_deref().unwrap_or("no diagnostic")
        );
    }
    ensure!(response.ok, "contradictory native preflight response");
    native_payload(response)
}

fn post_span_support(payload: Payload, channel: &ChannelId) -> Result<bool> {
    let history = check_history(
        channel_payload(payload)?,
        channel,
        HistoryBound::Latest,
        SPAN_SUPPORT_PAGE_LIMIT,
    )?;
    Ok(history.supports_attachment_spans)
}

/// List one page in the exact workspace and live session over pinned SSH.
///
/// Pass a continuation only from a prior page of this workspace and session.
/// The deadline covers connect through detach. Timeout, error or cancellation
/// closes the connection without retrying; no pane view is attached.
pub async fn list_workspace_channels(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    workspace: &str,
    after: Option<ChannelId>,
    deadline: Duration,
) -> Result<ChannelPage> {
    let operation = channel_list(workspace, after);
    let response = read_channels(config, pin, identity, session, &operation, deadline).await?;
    project_channels(response, workspace, list_after(&operation))
}

fn channel_list(workspace: &str, after: Option<ChannelId>) -> Operation {
    Operation::Channels {
        request: ChannelRequest::List {
            workspace_id: workspace.to_owned(),
            after,
            limit: CHANNEL_PAGE_LIMIT,
        },
    }
}

fn list_after(operation: &Operation) -> Option<&ChannelId> {
    let Operation::Channels {
        request: ChannelRequest::List { after, .. },
    } = operation
    else {
        unreachable!();
    };
    after.as_ref()
}

/// Read one page for a channel selected from this exact live session over pinned SSH.
///
/// The deadline covers connect through detach. Timeout, error or cancellation
/// closes the connection without retrying. This neither attaches a pane view,
/// subscribes to changes, nor advances the read position.
pub async fn read_channel_history(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    selected: &ChannelEntry,
    bound: HistoryBound,
    deadline: Duration,
) -> Result<HistoryPage> {
    let operation = history_operation(&selected.id, bound, MAX_PAGE_LIMIT);
    let response = read_channels(config, pin, identity, session, &operation, deadline).await?;
    project_history(response, &selected.id, bound, MAX_PAGE_LIMIT)
}

fn history_operation(channel_id: &ChannelId, bound: HistoryBound, limit: u16) -> Operation {
    let (before, after) = match bound {
        HistoryBound::Latest => (None, None),
        HistoryBound::Before(sequence) => (Some(sequence), None),
        HistoryBound::After(sequence) => (None, Some(sequence)),
    };
    Operation::Channels {
        request: ChannelRequest::History {
            supports_attachment_spans: true,
            channel_id: channel_id.clone(),
            before,
            after,
            limit,
            supports_file_attachments: true,
        },
    }
}

/// One backend-generated image preview, decoded and bounded before UI projection.
pub struct AttachmentPreview {
    /// Width in pixels, from 1 to 160.
    pub width: u32,
    /// Height in pixels, from 1 to 160.
    pub height: u32,
    /// Tightly packed, unpremultiplied RGBA pixels.
    pub rgba: Vec<u8>,
}

/// Fetch an attachment thumbnail under the selected channel's current read authority.
/// Never fetches the original or interprets a host path. `None` means no preview exists.
pub async fn read_attachment_preview(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    channel: &ChannelEntry,
    attachment_id: AttachmentId,
    deadline: Duration,
) -> Result<Option<AttachmentPreview>> {
    let response = read_channels(
        config,
        pin,
        identity,
        session,
        &Operation::Channels {
            request: ChannelRequest::GetAttachmentThumbnail {
                channel_id: channel.id.clone(),
                attachment_id: attachment_id.clone(),
            },
        },
        deadline,
    )
    .await?;
    let ChannelResponse::AttachmentThumbnail {
        attachment_id: returned,
        bytes,
    } = response
    else {
        bail!("unexpected channel attachment preview response");
    };
    ensure!(
        returned == attachment_id,
        "unexpected attachment preview identity"
    );
    bytes
        .map(|bytes| decode_attachment_preview(&bytes))
        .transpose()
}

fn decode_attachment_preview(png: &[u8]) -> Result<AttachmentPreview> {
    ensure!(
        (1..=MAX_THUMBNAIL_BYTES).contains(&png.len()),
        "attachment preview byte limit"
    );
    let header = png
        .strip_prefix(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR")
        .and_then(|header| header.first_chunk::<8>())
        .context("missing attachment preview dimensions")?;
    let width = u32::from_be_bytes(header[..4].try_into()?);
    let height = u32::from_be_bytes(header[4..].try_into()?);
    let max = MAX_THUMBNAIL_DIMENSION;
    ensure!(
        (1..=max).contains(&width) && (1..=max).contains(&height),
        "attachment preview dimensions exceed limits"
    );
    let rgba = bkpr_protocol::image_source::decode_png_rgba(
        png,
        width,
        height,
        bkpr_protocol::PixelFormat::Rgba,
        (width * height * 4) as usize,
    )?;
    Ok(AttachmentPreview {
        width,
        height,
        rgba,
    })
}

/// A verified local copy of one channel attachment, positioned at byte zero.
pub struct DownloadedAttachment {
    /// App-private copy. The caller owns its lifetime and export policy.
    pub file: std::fs::File,
    /// Sender's display basename, never a path.
    pub name: String,
    /// Declared media type, not a safety guarantee.
    pub mime_type: String,
}

/// Stream an attachment into a fresh private, disposable file. Verify the
/// exact session, attachment, length, ordered FIN, and SHA-256 before returning it.
/// The caller must not publish the file independently on error or cancellation.
#[allow(clippy::too_many_arguments)]
pub async fn download_attachment(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    channel: &ChannelEntry,
    attachment_id: AttachmentId,
    destination: std::fs::File,
    deadline: Duration,
) -> Result<DownloadedAttachment> {
    use std::io::{Read, Seek};
    use tokio_util::{compat::FuturesAsyncReadCompatExt as _, io::SyncIoBridge};

    let request = ChannelRequest::ReadFile {
        channel_id: channel.id.clone(),
        attachment_id: attachment_id.clone(),
    };
    request.validate()?;
    let prepared = prepare_channel_session(config, pin, session)?;
    let (_, download) = timeout(
        deadline,
        exchange(config, identity, prepared, None, async |client, _| {
            let mut stream = super::open_stream(client.opens).await?.compat();
            let response = client
                .request_on(
                    &mut stream,
                    &Operation::Channels { request },
                    MAX_ACK,
                    || Ok(()),
                )
                .await?;
            let ChannelResponse::AttachmentResolved { attachment } =
                channel_payload(native_payload(response)?)?
            else {
                bail!("unexpected attachment download response");
            };
            ensure!(
                attachment.id == attachment_id,
                "unexpected download identity"
            );
            let file = attachment.file.context("download omitted file metadata")?;
            ensure!(
                file.session_id == session.session_id,
                "attachment belongs to a different session"
            );
            let mut bridge = SyncIoBridge::new(stream);
            tokio::task::spawn_blocking(move || {
                let mut destination = destination;
                let digest = bkpr_protocol::bulk::receive(
                    &mut bridge,
                    &mut destination,
                    u64::from(attachment.byte_len),
                )?;
                ensure!(bridge.read(&mut [0])? == 0, "bytes after attachment FIN");
                let expected = file.sha256.as_bytes();
                ensure!(
                    expected.len() == 64
                        && digest.iter().enumerate().all(|(index, &byte)| {
                            let hex = b"0123456789abcdef";
                            expected[2 * index] == hex[usize::from(byte >> 4)]
                                && expected[2 * index + 1] == hex[usize::from(byte & 15)]
                        }),
                    "attachment digest differs from its descriptor"
                );
                destination.rewind()?;
                Ok(DownloadedAttachment {
                    file: destination,
                    name: file.display_name,
                    mime_type: file.mime_type,
                })
            })
            .await?
        }),
    )
    .await
    .context("attachment download deadline expired")??;
    Ok(download)
}

async fn read_channels(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    operation: &Operation,
    deadline: Duration,
) -> Result<ChannelResponse> {
    let Operation::Channels { request } = operation else {
        unreachable!();
    };
    request.validate()?;
    let prepared = prepare_channel_session(config, pin, session)?;
    let (_, payload) = timeout(
        deadline,
        exchange(config, identity, prepared, None, async |client, _| {
            client.request(operation, MAX_METADATA).await
        }),
    )
    .await
    .context("foreground SSH channel read deadline expired")??;
    channel_payload(payload)
}

fn prepare_channel_session<'a>(
    config: &Config,
    pin: &HostPin,
    session: &'a SessionInfo,
) -> Result<PreparedNative<'a>> {
    prepare(
        config,
        pin,
        session.name.clone(),
        Some(SessionFence {
            session_id: &session.session_id,
            daemon_id: &session.daemon_id,
            session_instance_id: Some(&session.session_instance_id),
        }),
    )
}

fn channel_payload(payload: Payload) -> Result<ChannelResponse> {
    match payload {
        Payload::Channels(response) => Ok(response),
        _ => bail!("native channel read returned a non-channel payload"),
    }
}

async fn observe_channel(
    client: &mut NativeClient<'_>,
    channel_id: &ChannelId,
    updates: &mpsc::Sender<ChannelUpdate>,
) -> Result<()> {
    let Ok(delivery) = updates.reserve().await else {
        return Ok(());
    };
    let page = watch_history(client, channel_id, HistoryBound::Latest, MAX_PAGE_LIMIT).await?;
    let mut through = last_post(&page);
    let mut cursor = page.cursor.clone();
    let mut more = false;
    delivery.send(ChannelUpdate::Snapshot(page));

    loop {
        let Ok(delivery) = updates.reserve().await else {
            return Ok(());
        };
        let previous = cursor.sequence;
        let response = watch_request(
            client,
            Operation::Channels {
                request: ChannelRequest::Subscribe {
                    channel_id: channel_id.clone(),
                    after: Some(cursor),
                    limit: MAX_PAGE_LIMIT,
                    wait_ms: if more { 0 } else { MAX_WAIT_MS },
                },
            },
        )
        .await?;
        let batch = project_changes(response, channel_id, previous)?;
        cursor = batch.cursor;
        more = batch.more;
        if batch.posts == 0 {
            if batch.closed {
                delivery.send(ChannelUpdate::Closed);
                return Ok(());
            }
            continue;
        }

        let mut remaining = batch.posts;
        let mut delivery = delivery;
        // A post contributes one public change. This bounds catch-up by this batch
        // even while more posts arrive, and reserves queue capacity before each read.
        loop {
            let page =
                watch_history(client, channel_id, HistoryBound::After(through), remaining).await?;
            ensure!(
                page.cursor.sequence >= cursor.sequence,
                "native history predates the observed channel changes"
            );
            let count = page.messages.len() as u16;
            if !covers_posts(&page, through, remaining) {
                let page =
                    watch_history(client, channel_id, HistoryBound::Latest, MAX_PAGE_LIMIT).await?;
                ensure!(
                    page.cursor.sequence >= cursor.sequence,
                    "native replacement history predates the observed channel changes"
                );
                through = last_post(&page);
                cursor = page.cursor.clone();
                more = false;
                delivery.send(ChannelUpdate::Snapshot(page));
                break;
            }
            through = last_post(&page);
            remaining -= count;
            if page.next_after.is_none() {
                // This history snapshot covers every post through its own cursor,
                // including commits after the subscription reply.
                cursor = page.cursor.clone();
                more = false;
            }
            delivery.send(ChannelUpdate::Appended(page));
            if remaining == 0 {
                break;
            }
            let Ok(next) = updates.reserve().await else {
                return Ok(());
            };
            delivery = next;
        }
        if batch.closed {
            if let Ok(delivery) = updates.reserve().await {
                delivery.send(ChannelUpdate::Closed);
            }
            return Ok(());
        }
    }
}

async fn watch_request(
    client: &mut NativeClient<'_>,
    operation: Operation,
) -> Result<ChannelResponse> {
    let payload = timeout(
        CHANNEL_WATCH_IO_TIMEOUT,
        client.request(&operation, MAX_METADATA),
    )
    .await
    .context("foreground SSH channel watch request deadline expired")??;
    channel_payload(payload)
}

async fn watch_history(
    client: &mut NativeClient<'_>,
    channel_id: &ChannelId,
    bound: HistoryBound,
    limit: u16,
) -> Result<HistoryPage> {
    let response = watch_request(client, history_operation(channel_id, bound, limit)).await?;
    project_history(response, channel_id, bound, limit)
}

fn last_post(page: &HistoryPage) -> u64 {
    page.messages.last().map_or(0, |post| post.sequence)
}

fn covers_posts(page: &HistoryPage, through: u64, remaining: u16) -> bool {
    let count = page.messages.len() as u16;
    // History projection already checked strict ascending order and the lower
    // bound. Equality here additionally rules out holes anywhere in the page.
    count != 0
        && last_post(page) - through == u64::from(count)
        && (count == remaining || page.next_after.is_some())
}

struct ChangeBatch {
    cursor: ChannelCursor,
    posts: u16,
    more: bool,
    closed: bool,
}

fn project_changes(
    response: ChannelResponse,
    channel_id: &ChannelId,
    mut previous: u64,
) -> Result<ChangeBatch> {
    let ChannelResponse::Changes {
        cursor,
        changes,
        more,
        status,
    } = response
    else {
        bail!("native subscription returned an unexpected response");
    };
    ensure!(
        &cursor.channel_id == channel_id && cursor.sequence >= previous,
        "native subscription returned a foreign or backward cursor"
    );
    let closed = status == ChannelSubscriptionStatus::Closed;
    ensure!(
        changes.len() <= usize::from(MAX_PAGE_LIMIT)
            && (!more || (!closed && changes.len() == usize::from(MAX_PAGE_LIMIT))),
        "native subscription returned an invalid continuation"
    );
    let mut posts = 0;
    for change in changes {
        ensure!(
            change.sequence > previous && change.sequence <= cursor.sequence,
            "native subscription returned changes outside the cursor bounds"
        );
        if change.kind == ChannelChangeKind::Post {
            posts += 1;
        }
        previous = change.sequence;
    }
    ensure!(
        !more || cursor.sequence == previous,
        "native subscription cursor skipped changes beyond its page"
    );
    Ok(ChangeBatch {
        cursor,
        posts,
        more,
        closed,
    })
}

fn user_can_post(channel: &ChannelSummary) -> bool {
    !channel.direct && channel.role_thread.is_none_or(|thread| !thread.archived)
}

fn checked_channel_list(
    response: ChannelResponse,
    workspace: &str,
    after: Option<&ChannelId>,
) -> Result<(Vec<ChannelSummary>, Option<ChannelId>)> {
    let ChannelResponse::Listed {
        channels,
        next_after,
    } = response
    else {
        bail!("native channel list returned an unexpected response");
    };
    ensure!(
        channels.len() <= usize::from(CHANNEL_PAGE_LIMIT),
        "native channel list exceeded the requested page size"
    );
    // The native codec validates ID syntax; this binds rows and keyset progress to the request.
    let mut previous = after;
    for channel in &channels {
        ensure!(
            channel.workspace_id == workspace,
            "native channel list returned a channel from another workspace"
        );
        ensure!(
            previous.is_none_or(|id| id < &channel.id),
            "native channel list did not advance in ID order"
        );
        previous = Some(&channel.id);
    }
    ensure!(
        next_after
            .as_ref()
            .is_none_or(|id| channels.last().is_some_and(|last| &last.id == id)),
        "native channel list continuation did not match the page boundary"
    );
    Ok((channels, next_after))
}

fn project_channels(
    response: ChannelResponse,
    workspace: &str,
    after: Option<&ChannelId>,
) -> Result<ChannelPage> {
    let (channels, next_after) = checked_channel_list(response, workspace, after)?;
    Ok(ChannelPage {
        channels: channels
            .into_iter()
            .map(|channel| ChannelEntry {
                can_post: user_can_post(&channel),
                workspace_id: channel.workspace_id,
                id: channel.id,
                name: channel.name,
                direct: channel.direct,
            })
            .collect(),
        next_after,
    })
}

struct CheckedHistory {
    messages: Vec<ChannelMessage>,
    next_before: Option<u64>,
    next_after: Option<u64>,
    cursor: ChannelCursor,
    supports_attachment_spans: bool,
}

fn check_history(
    response: ChannelResponse,
    channel: &ChannelId,
    bound: HistoryBound,
    limit: u16,
) -> Result<CheckedHistory> {
    let ChannelResponse::History {
        messages,
        next_before,
        next_after,
        cursor,
        supports_attachment_spans,
    } = response
    else {
        bail!("native channel history returned an unexpected response");
    };
    ensure!(
        &cursor.channel_id == channel,
        "native history cursor belongs to a different channel"
    );
    ensure!(
        messages.len() <= usize::from(limit),
        "native history exceeded the requested page size"
    );
    ensure!(
        !matches!(bound, HistoryBound::Latest) || next_after.is_none(),
        "native latest history did not reach the newest retained post"
    );
    let mut previous = match bound {
        HistoryBound::After(sequence) => sequence,
        _ => 0,
    };
    for entry in &messages {
        let sequence = entry.message.sequence;
        ensure!(
            sequence > previous
                && !matches!(bound, HistoryBound::Before(before) if sequence >= before),
            "native history sequences did not advance in order within the requested bound"
        );
        previous = sequence;
    }
    let first = messages.first().map(|entry| entry.message.sequence);
    let last = messages.last().map(|entry| entry.message.sequence);
    ensure!(
        next_before.is_none_or(|sequence| sequence > 1 && Some(sequence) == first)
            && next_after.is_none_or(|sequence| Some(sequence) == last),
        "native history continuation did not match the page boundary"
    );
    Ok(CheckedHistory {
        messages,
        next_before,
        next_after,
        cursor,
        supports_attachment_spans,
    })
}

fn project_history(
    response: ChannelResponse,
    channel: &ChannelId,
    bound: HistoryBound,
    limit: u16,
) -> Result<HistoryPage> {
    let CheckedHistory {
        messages,
        next_before,
        next_after,
        cursor,
        ..
    } = check_history(response, channel, bound, limit)?;
    Ok(HistoryPage {
        messages: messages
            .into_iter()
            .map(|entry| MessageEntry {
                author: entry.message.author.display_name,
                text: entry.text,
                attachment_spans: entry.attachment_spans,
                sequence: entry.message.sequence,
                presentation: MessagePresentation {
                    id: Some(entry.message.id),
                    posted_at_ms: Some(entry.message.posted_at_ms),
                    intent: entry.message.intent,
                    reply_to: entry.message.reply_to,
                    has_source: entry.message.source.is_some(),
                    coordinator: entry.message.role.is_some(),
                },
                attachments: entry
                    .attachments
                    .into_iter()
                    .enumerate()
                    .map(|(slot, attachment)| {
                        let previewable = attachment.may_have_thumbnail();
                        let reference = attachment.reference(slot);
                        let (name, mime_type) = attachment.file.map_or_else(
                            || ("PNG image".to_owned(), "image/png".to_owned()),
                            |file| (file.display_name, file.mime_type),
                        );
                        MessageAttachment {
                            id: attachment.id,
                            reference,
                            byte_len: attachment.byte_len,
                            description: attachment.alt_text,
                            previewable,
                            name,
                            mime_type,
                        }
                    })
                    .collect(),
            })
            .collect(),
        next_before,
        next_after,
        cursor,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::channels::{
        ChannelChange, ChannelSummary, MembershipMode, MessageId, MessageSummary, Participant,
        ParticipantId, ParticipantKind,
    };

    fn listed(rows: &[(&str, &str)], next_after: Option<&str>) -> ChannelResponse {
        ChannelResponse::Listed {
            channels: rows
                .iter()
                .map(|&(workspace, id)| ChannelSummary {
                    id: ChannelId(id.into()),
                    workspace_id: workspace.into(),
                    name: "Display".into(),
                    membership: MembershipMode::WorkspaceWide,
                    settings: Default::default(),
                    last_sequence: 0,
                    read_through: 0,
                    unread_attention: false,
                    direct: false,
                    role_thread: None,
                    unread_attention_count: 0,
                })
                .collect(),
            next_after: next_after.map(|id| ChannelId(id.into())),
        }
    }

    #[test]
    fn list_refuses_rows_or_continuations_outside_the_workspace_keyset() {
        let after = ChannelId("a".into());
        let rows = [("workspace", "b"), ("workspace", "c")];
        let page = project_channels(listed(&rows, Some("c")), "workspace", Some(&after)).unwrap();
        assert_eq!(page.next_after, Some(ChannelId("c".into())));
        for (rows, next_after) in [
            (&[("other", "b")][..], Some("b")),
            (&[("workspace", "a")][..], None),
            (&[("workspace", "c"), ("workspace", "b")][..], None),
            (&rows[..], Some("d")),
            (&[][..], Some("b")),
        ] {
            assert!(project_channels(listed(rows, next_after), "workspace", Some(&after)).is_err());
        }
        let ids: Vec<_> = (0..=CHANNEL_PAGE_LIMIT)
            .map(|index| format!("b{index:02}"))
            .collect();
        let rows: Vec<_> = ids.iter().map(|id| ("workspace", id.as_str())).collect();
        assert!(project_channels(listed(&rows, None), "workspace", Some(&after)).is_err());
    }

    #[test]
    fn channel_projection_exposes_user_post_capability() {
        use bkpr_protocol::roles::{RoleThread, WorkspaceRole};

        let mut response = listed(
            &[
                ("workspace", "active"),
                ("workspace", "archived"),
                ("workspace", "direct"),
            ],
            None,
        );
        let ChannelResponse::Listed { channels, .. } = &mut response else {
            unreachable!();
        };
        channels[0].role_thread = Some(RoleThread {
            role: WorkspaceRole::Coordinator,
            archived: false,
        });
        channels[1].role_thread = Some(RoleThread {
            role: WorkspaceRole::Coordinator,
            archived: true,
        });
        channels[2].direct = true;
        // Keep read-only channels in the catalog.
        let page = project_channels(response, "workspace", None).unwrap();
        assert_eq!(
            page.channels
                .iter()
                .map(|channel| (channel.id.as_ref(), channel.can_post))
                .collect::<Vec<_>>(),
            [("active", true), ("archived", false), ("direct", false)]
        );
    }

    #[test]
    fn upload_rejection_does_not_claim_authority_loss() {
        let response = |failure| Response {
            version: bkpr_protocol::PROTOCOL_VERSION,
            ok: false,
            result: None,
            error: Some("attachment quota exhausted".into()),
            failure,
        };
        for failure in [
            None,
            Some(RequestFailure::Busy {
                target_id: "channel".into(),
            }),
        ] {
            let error = upload_payload(response(failure)).unwrap_err();
            assert!(!error.is::<AuthorityChanged>());
        }
        let error = upload_payload(response(Some(RequestFailure::SessionClosing {
            outcome: RequestOutcome::NotDispatched,
        })))
        .unwrap_err();
        assert!(error.is::<AuthorityChanged>());
    }

    #[test]
    fn post_failure_needs_positive_evidence_of_rejection_after_dispatch() {
        let channel = ChannelId("selected".into());
        let response = |failure| Response {
            version: bkpr_protocol::PROTOCOL_VERSION,
            ok: false,
            result: None,
            error: Some("native request failed".into()),
            failure,
        };
        for failure in [
            None,
            Some(RequestFailure::SessionClosing {
                outcome: RequestOutcome::Unknown,
            }),
        ] {
            assert!(matches!(
                post_outcome(
                    response(failure),
                    &channel,
                    "exact text".into(),
                    &[],
                    vec![]
                ),
                PostOutcome::Unknown(_)
            ));
        }
        assert!(matches!(
            post_outcome(
                response(Some(RequestFailure::SessionClosing {
                    outcome: RequestOutcome::NotDispatched,
                })),
                &channel,
                "exact text".into(),
                &[],
                vec![],
            ),
            PostOutcome::AuthorityChanged(_)
        ));
    }

    #[test]
    fn post_outcome_follows_dispatch_and_receipt_not_cleanup() {
        let timeout = || Err(anyhow::anyhow!("deadline expired"));
        assert!(matches!(
            PostProgress::BeforeDispatch.finish(timeout()),
            PostOutcome::Rejected(_)
        ));
        assert!(matches!(
            PostProgress::BeforeDispatch.finish(Err(AuthorityChanged("session changed").into())),
            PostOutcome::AuthorityChanged(_)
        ));
        assert!(matches!(
            PostProgress::Dispatched.finish(timeout()),
            PostOutcome::Unknown(_)
        ));
    }

    #[test]
    fn a_valid_receipt_survives_failed_detach() {
        let accepted = MessageEntry {
            author: "Author".into(),
            text: "exact text".into(),
            sequence: 4,
            presentation: MessagePresentation::default(),
            attachments: Vec::new(),
            attachment_spans: Vec::new(),
        };
        assert!(matches!(
            PostProgress::Resolved(PostOutcome::Accepted(accepted))
                .finish(Err(anyhow::anyhow!("could not detach"))),
            PostOutcome::Accepted(message) if message.sequence == 4
        ));
    }

    #[tokio::test]
    async fn cancelling_post_cleanup_keeps_the_verified_receipt() {
        let (stop, cancelled) = tokio::sync::oneshot::channel();
        let outcome = settle_post(async { cancelled.await.unwrap() }, async |progress| {
            *progress = PostProgress::Resolved(PostOutcome::Accepted(MessageEntry {
                author: "Author".into(),
                text: "exact text".into(),
                sequence: 4,
                presentation: MessagePresentation::default(),
                attachments: Vec::new(),
                attachment_spans: Vec::new(),
            }));
            stop.send(()).unwrap();
            std::future::pending().await
        })
        .await;
        assert!(matches!(outcome, PostOutcome::Accepted(message) if message.sequence == 4));
    }

    #[test]
    fn plain_post_receipt_allows_only_the_exact_implicit_coordinator_mention() {
        let desk = ChannelId("desk".into());
        let ChannelResponse::History { mut messages, .. } =
            history(desk.as_ref(), &[7], None, None)
        else {
            unreachable!();
        };
        let mut message = messages.pop().unwrap().message;
        let coordinator = Participant {
            id: ParticipantId("coordinator-id".into()),
            kind: ParticipantKind::Agent,
            display_name: "Coordinator".into(),
        };
        let outcome = |message| {
            post_outcome(
                Response {
                    version: bkpr_protocol::PROTOCOL_VERSION,
                    ok: true,
                    result: Some(Payload::Channels(ChannelResponse::Posted {
                        channel_id: Some(desk.clone()),
                        message,
                        wake_count: 1,
                        attention: false,
                        reply_ack: None,
                    })),
                    error: None,
                    failure: None,
                },
                &desk,
                "plain body".into(),
                &[],
                vec![],
            )
        };
        message.mentions.push(coordinator.id.clone());
        assert!(matches!(outcome(message.clone()), PostOutcome::Unknown(_)));
        message.coordinator_addressee = Some(coordinator.clone());
        assert!(
            matches!(outcome(message.clone()), PostOutcome::Accepted(post)
            if post.text == "plain body" && post.sequence == 7)
        );
        message.mentions.clear();
        assert!(matches!(outcome(message.clone()), PostOutcome::Unknown(_)));
        message
            .mentions
            .push(ParticipantId("unrelated-agent".into()));
        assert!(matches!(outcome(message.clone()), PostOutcome::Unknown(_)));
        message.mentions.push(coordinator.id.clone());
        assert!(matches!(outcome(message.clone()), PostOutcome::Unknown(_)));
        message.mentions.remove(0);
        message.coordinator_addressee = Some(Participant {
            kind: ParticipantKind::User,
            ..coordinator
        });
        assert!(matches!(outcome(message), PostOutcome::Unknown(_)));
    }

    #[tokio::test]
    async fn async_bulk_upload_matches_protocol_framing() {
        let content = vec![0x5a; 64 * 1024 + 17];
        let mut expected = Vec::new();
        bkpr_protocol::bulk::send(
            &mut content.as_slice(),
            &mut expected,
            content.len() as u64,
            |_| Ok(()),
        )
        .unwrap();
        let (mut writer, mut reader) = tokio::io::duplex(16 * 1024);
        let writing = tokio::spawn({
            let content = content.clone();
            async move {
                let mut source = content.as_slice();
                send_bulk_file(&mut source, &mut writer, content.len() as u64)
                    .await
                    .unwrap()
            }
        });
        let mut actual = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut actual)
            .await
            .unwrap();
        let digest = writing.await.unwrap();
        assert_eq!(actual, expected);
        assert_eq!(&digest[..], &expected[expected.len() - 32..]);
    }

    fn descriptor(name: &str) -> AttachmentDescriptor {
        use bkpr_protocol::channels::{AttachmentFile, AttachmentMediaType};
        AttachmentDescriptor {
            id: AttachmentId(format!("attachment-{name}")),
            media_type: AttachmentMediaType::File,
            alt_text: None,
            byte_len: 7,
            file: Some(AttachmentFile {
                session_id: "session".into(),
                host_path: "/tmp/file".into(),
                display_name: name.into(),
                mime_type: "text/plain".into(),
                sha256: "0".repeat(64),
                download_only: false,
            }),
        }
    }

    #[test]
    fn post_receipt_must_match_the_uploaded_attachment_references() {
        let channel = ChannelId("selected".into());
        let attachment = descriptor("notes.txt");
        let ChannelResponse::History { mut messages, .. } =
            history(channel.as_ref(), &[7], None, None)
        else {
            unreachable!();
        };
        let mut message = messages.pop().unwrap().message;
        message.attachments.push(attachment.id.clone());
        let response = Response {
            version: bkpr_protocol::PROTOCOL_VERSION,
            ok: true,
            result: Some(Payload::Channels(ChannelResponse::Posted {
                channel_id: Some(channel.clone()),
                message: message.clone(),
                wake_count: 0,
                attention: false,
                reply_ack: None,
            })),
            error: None,
            failure: None,
        };
        let body = "[File 1] repeated [File 1]";
        let span = ChannelAttachmentSpan {
            start: 18,
            end: 26,
            attachment_id: attachment.id.clone(),
        };
        let PostOutcome::Accepted(accepted) = post_outcome(
            response.clone(),
            &channel,
            body.into(),
            std::slice::from_ref(&attachment),
            vec![span.clone()],
        ) else {
            panic!("matching attachment receipt was not accepted");
        };
        assert_eq!(accepted.attachments.len(), 1);
        assert_eq!(accepted.attachments[0].id, attachment.id);
        assert_eq!(accepted.attachments[0].name, "notes.txt");
        assert_eq!(accepted.attachment_spans, [span]);
        assert!(matches!(
            post_outcome(
                response.clone(),
                &channel,
                body.into(),
                std::slice::from_ref(&attachment),
                vec![],
            ),
            PostOutcome::Accepted(post) if post.text == body && post.attachment_spans.is_empty()
        ));
        assert!(matches!(
            post_outcome(response.clone(), &channel, body.into(), &[], vec![]),
            PostOutcome::Unknown(_)
        ));
        let other = descriptor("other.txt");
        assert!(matches!(
            post_outcome(response, &channel, body.into(), &[other], vec![]),
            PostOutcome::Unknown(_)
        ));
    }

    #[test]
    fn post_needs_a_matching_receipt_and_keeps_canonical_sequence() {
        let channel = ChannelId("selected".into());
        let ChannelResponse::History { mut messages, .. } =
            history(channel.as_ref(), &[7], None, None)
        else {
            unreachable!();
        };
        let message = messages.pop().unwrap().message;
        let response = |channel_id| Response {
            version: bkpr_protocol::PROTOCOL_VERSION,
            ok: true,
            result: Some(Payload::Channels(ChannelResponse::Posted {
                channel_id,
                message: message.clone(),
                wake_count: 0,
                attention: false,
                reply_ack: None,
            })),
            error: None,
            failure: None,
        };
        let exact_text = "  explicit body  \n";
        let outcome = post_outcome(
            response(Some(channel.clone())),
            &channel,
            exact_text.into(),
            &[],
            vec![],
        );
        let PostOutcome::Accepted(accepted) = outcome else {
            panic!("matching commit receipt was not accepted: {outcome:?}");
        };
        assert_eq!(accepted.sequence, 7);
        assert_eq!(accepted.author, "Author");
        assert_eq!(accepted.text, exact_text);
        for channel_id in [None, Some(ChannelId("other".into()))] {
            assert!(matches!(
                post_outcome(
                    response(channel_id),
                    &channel,
                    exact_text.into(),
                    &[],
                    vec![]
                ),
                PostOutcome::Unknown(_)
            ));
        }
        let mut contradictory = response(Some(channel.clone()));
        contradictory.ok = false;
        assert!(matches!(
            post_outcome(contradictory, &channel, exact_text.into(), &[], vec![]),
            PostOutcome::Unknown(_)
        ));
    }

    fn history(
        channel: &str,
        sequences: &[u64],
        next_before: Option<u64>,
        next_after: Option<u64>,
    ) -> ChannelResponse {
        ChannelResponse::History {
            supports_attachment_spans: false,
            messages: sequences
                .iter()
                .map(|&sequence| ChannelMessage {
                    attachment_spans: Vec::new(),
                    message: MessageSummary {
                        id: MessageId(format!("message-{sequence}")),
                        sequence,
                        author: Participant {
                            id: ParticipantId("author-id".into()),
                            kind: ParticipantKind::User,
                            display_name: "Author".into(),
                        },
                        posted_at_ms: 0,
                        intent: Default::default(),
                        mentions: Vec::new(),
                        reply_to: None,
                        attachments: Vec::new(),
                        mention_spans: Vec::new(),
                        source: None,
                        role: None,
                        coordinator_addressee: None,
                    },
                    text: "Original text".into(),
                    attachments: Vec::new(),
                    current_delegation: None,
                })
                .collect(),
            next_before,
            next_after,
            cursor: ChannelCursor {
                channel_id: ChannelId(channel.into()),
                sequence: 10,
            },
        }
    }

    #[test]
    fn history_projects_only_committed_attachment_spans() {
        let channel = ChannelId("selected".into());
        let mut response = history(channel.as_ref(), &[7], None, None);
        let ChannelResponse::History { messages, .. } = &mut response else {
            unreachable!();
        };
        let post = &mut messages[0];
        let attachment = descriptor("notes.txt");
        let body = "é [File 1] [File 1]";
        let span = ChannelAttachmentSpan {
            start: 12,
            end: 20,
            attachment_id: attachment.id.clone(),
        };
        post.text = body.into();
        post.message.attachments.push(attachment.id.clone());
        post.attachments.push(attachment);
        let legacy = response.clone();
        let ChannelResponse::History {
            messages,
            supports_attachment_spans,
            ..
        } = &mut response
        else {
            unreachable!();
        };
        *supports_attachment_spans = true;
        messages[0].attachment_spans.push(span.clone());

        let projected = |response| {
            project_history(response, &channel, HistoryBound::Latest, 1)
                .unwrap()
                .messages
                .pop()
                .unwrap()
        };
        let post = projected(response);
        assert_eq!(post.text, body);
        assert_eq!(post.attachment_spans, [span]);
        let literal = projected(legacy);
        assert_eq!(literal.text, post.text);
        assert_eq!(literal.attachments, post.attachments);
        assert!(literal.attachment_spans.is_empty());
    }

    #[test]
    fn span_support_requires_valid_history_in_the_selected_channel() {
        let channel = ChannelId("selected".into());
        let legacy = history(channel.as_ref(), &[7], None, None);
        let mut modern = legacy.clone();
        let ChannelResponse::History {
            supports_attachment_spans,
            ..
        } = &mut modern
        else {
            unreachable!();
        };
        *supports_attachment_spans = true;
        let support = |reply| post_span_support(Payload::Channels(reply), &channel);
        assert!(support(modern).unwrap());
        assert!(!support(legacy).unwrap());
        for reply in [
            history("foreign", &[], None, None),
            history(channel.as_ref(), &[7, 8], None, None),
            history(channel.as_ref(), &[7], None, Some(7)),
            listed(&[], None),
        ] {
            assert!(support(reply).is_err());
        }
    }

    #[test]
    fn refused_span_probe_does_not_make_post_delivery_ambiguous() {
        let channel = ChannelId("selected".into());
        let make_response = |failure| Response {
            version: bkpr_protocol::PROTOCOL_VERSION,
            ok: false,
            result: None,
            error: Some("could not read channel history".into()),
            failure: Some(failure),
        };
        let outcome = |response| {
            let result = post_preflight_payload(response)
                .and_then(|payload| post_span_support(payload, &channel))
                .map(|_| ());
            PostProgress::BeforeDispatch.finish(result)
        };
        assert!(matches!(
            outcome(make_response(RequestFailure::Busy {
                target_id: "selected".into(),
            })),
            PostOutcome::Rejected(_)
        ));
        assert!(matches!(
            outcome(make_response(RequestFailure::SessionClosing {
                outcome: RequestOutcome::NotDispatched,
            })),
            PostOutcome::AuthorityChanged(_)
        ));
    }

    #[test]
    fn history_refuses_other_channels_and_nonprogressing_pages() {
        let channel = ChannelId("selected".into());
        for bound in [HistoryBound::Before(6), HistoryBound::After(3)] {
            let page = project_history(
                history("selected", &[4, 5], Some(4), Some(5)),
                &channel,
                bound,
                MAX_PAGE_LIMIT,
            )
            .unwrap();
            assert_eq!((page.next_before, page.next_after), (Some(4), Some(5)));
        }
        for (response, bound) in [
            (history("other", &[], None, None), HistoryBound::Latest),
            (
                history("selected", &[4], None, None),
                HistoryBound::Before(4),
            ),
            (
                history("selected", &[4], None, None),
                HistoryBound::After(4),
            ),
            (
                history("selected", &[4, 4], None, None),
                HistoryBound::Latest,
            ),
            (
                history("selected", &[4, 5], Some(5), None),
                HistoryBound::Latest,
            ),
            (
                history("selected", &[4, 5], None, Some(4)),
                HistoryBound::After(3),
            ),
            (
                history("selected", &[], None, Some(4)),
                HistoryBound::After(3),
            ),
        ] {
            assert!(project_history(response, &channel, bound, MAX_PAGE_LIMIT).is_err());
        }
    }

    fn changes(
        channel: &str,
        sequence: u64,
        changes: &[(u64, ChannelChangeKind)],
        more: bool,
        status: ChannelSubscriptionStatus,
    ) -> ChannelResponse {
        ChannelResponse::Changes {
            cursor: ChannelCursor {
                channel_id: ChannelId(channel.into()),
                sequence,
            },
            changes: changes
                .iter()
                .map(|&(sequence, kind)| ChannelChange { sequence, kind })
                .collect(),
            more,
            status,
        }
    }

    #[test]
    fn subscriptions_accept_filtered_positions_and_final_posts() {
        use ChannelChangeKind::{Post, Settings};
        use ChannelSubscriptionStatus::{Active, Closed};

        let channel = ChannelId("selected".into());
        let idle =
            project_changes(changes("selected", 12, &[], false, Active), &channel, 10).unwrap();
        assert_eq!(
            (idle.cursor.sequence, idle.posts, idle.closed),
            (12, 0, false)
        );
        let final_page = project_changes(
            changes("selected", 21, &[(15, Settings), (19, Post)], false, Closed),
            &channel,
            12,
        )
        .unwrap();
        assert_eq!(
            (
                final_page.cursor.sequence,
                final_page.posts,
                final_page.closed
            ),
            (21, 1, true)
        );
    }

    #[test]
    fn subscriptions_reject_foreign_rewound_and_inconsistent_pages() {
        use ChannelChangeKind::Post;
        use ChannelSubscriptionStatus::Active;

        let channel = ChannelId("selected".into());
        for response in [
            changes("other", 12, &[], false, Active),
            changes("selected", 9, &[], false, Active),
            changes("selected", 12, &[(10, Post)], false, Active),
            changes("selected", 12, &[(13, Post)], false, Active),
            changes("selected", 12, &[(12, Post), (11, Post)], false, Active),
            changes("selected", 12, &[(11, Post)], true, Active),
        ] {
            assert!(project_changes(response, &channel, 10).is_err());
        }
    }

    #[test]
    fn catch_up_requires_contiguous_post_coverage_or_another_page() {
        let channel = ChannelId("selected".into());
        for (sequences, next_after, remaining, can_append) in [
            (&[4, 5][..], None, 2, true),
            (&[4, 5][..], Some(5), 3, true),
            (&[4, 5][..], None, 3, false),
            (&[5, 6][..], None, 2, false),
            (&[4, 6][..], Some(6), 2, false),
            (&[][..], None, 1, false),
        ] {
            let page = project_history(
                history("selected", sequences, None, next_after),
                &channel,
                HistoryBound::After(3),
                MAX_PAGE_LIMIT,
            )
            .unwrap();
            assert_eq!(covers_posts(&page, 3, remaining), can_append);
        }
    }
}
