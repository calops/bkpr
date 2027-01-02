use super::{
    AuthorityChanged, Config, HostPin, MAX_ACK, MAX_METADATA, NativeClient, NativeRejection,
    UserIdentity, control_payload, exchange, native_payload,
    observer::{native_detached, native_lifetime, watch_registered_with_events},
    prepare_exact_session,
    prompts::role_activity,
    read_native_response, validate_identity,
};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{
    HarnessKind, HarnessModel, Operation, Payload, RequestFailure, RequestOutcome, Response,
    SessionInfo, bulk,
    channels::{
        AttachmentDescriptor, AttachmentFileSpec, AttachmentId, AttachmentMediaType,
        ChannelCatalogChange, ChannelCatalogCursor, ChannelCatalogPage, ChannelChangeKind,
        ChannelCursor, ChannelId, ChannelMentionBinding, ChannelMessage, ChannelPost,
        ChannelRequest, ChannelResponse, ChannelSubscriptionStatus, ChannelSummary,
        MAX_ATTACHMENTS, MAX_PAGE_LIMIT, MAX_THUMBNAIL_BYTES, MAX_THUMBNAIL_DIMENSION, MAX_WAIT_MS,
        MessageId, MessageSummary, ParticipantId, ParticipantKind, PostIntent, QuestionAction,
    },
};
use futures::FutureExt as _;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::File,
    future::Future,
    io::{Read, Seek as _},
    path::Path,
    pin::{Pin, pin},
    sync::Arc,
    time::Duration,
};
use tokio::io::AsyncWriteExt;
use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};

pub use bkpr_protocol::channels::{
    ANSWER_NO, ANSWER_YES, AnswerError, AnsweredQuestion, OpenQuestions, Question, QuestionAnswer,
    QuestionAnswers, QuestionForm, QuestionKind, QuestionOption, QuestionState,
};
pub use bkpr_protocol::channels::{
    ChannelAttachmentSpan, ChannelMentionSpan, ChannelResolvedMentionSpan, ChannelRosterEntry,
    MAX_MENTIONS, MAX_POST_BYTES,
};

const CHANNEL_PAGE_LIMIT: u16 = 32;
const SPAN_SUPPORT_PAGE_LIMIT: u16 = 1;
const CHANNEL_WATCH_IO_TIMEOUT: Duration = Duration::from_secs(10);
const CHANNEL_BUSY_DELAYS: [Duration; 2] = [Duration::from_millis(50), Duration::from_millis(200)];
const CATALOG_BUSY_DELAY: Duration = Duration::from_millis(50);
const MAX_CATALOG_BUSY_DELAY: Duration = Duration::from_secs(2);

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
    /// Forms waiting for the user when this channel was listed, if any.
    pub open_questions: Option<OpenQuestions>,
}

/// The channels of one workspace where forms wait for the user. A channel without an entry has
/// none.
pub type OpenForms = HashMap<ChannelId, OpenQuestions>;

/// What the catalog last reported about the channels of one workspace.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WorkspaceChannels {
    /// Where forms wait for the user.
    pub open_forms: OpenForms,
    /// [`ChannelEntry::can_post`] of every reported channel.
    pub can_post: HashMap<ChannelId, bool>,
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
    /// Exact committed byte ranges in `text` that name addressed participants, for display only.
    pub mention_spans: Vec<ChannelResolvedMentionSpan>,
    /// Questions the post asks. `text` also has them in Markdown, from `fallback_start` on.
    pub question_form: Option<Box<QuestionForm>>,
    /// The form this post answers.
    pub question_answer: Option<Box<AnsweredQuestion>>,
}

/// Server-established author identity and agent observations, independent of the display name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthorIdentity {
    /// Stable channel participant identity.
    pub id: ParticipantId,
    /// Server-established participant category.
    pub kind: ParticipantKind,
    /// Authenticated agent harness at commit, when the server retained it.
    pub harness: Option<HarnessKind>,
    /// Authenticated model observation at commit, never refreshed from the live roster.
    pub model: Option<Arc<HarnessModel>>,
}

/// One participant addressed at commit time, never an assertion about notification delivery.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct MessageRecipient {
    /// Exact participant ID from the committed message.
    pub id: ParticipantId,
    /// Name retained by the daemon for this exact recipient, if available.
    pub name_at_commit: Option<String>,
    /// This exact recipient was addressed as the Coordinator at commit time.
    pub coordinator: bool,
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
    /// Committed author identity, when available.
    pub author_identity: Option<AuthorIdentity>,
    /// Committed recipients in the daemon's order, including for backend events.
    pub recipients: Vec<MessageRecipient>,
}

/// An immutable attachment in the displayed post's channel.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MessageAttachment {
    /// Channel-scoped ID, not a local file path.
    pub id: AttachmentId,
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
    /// The posted descriptor without its host path, to compare a later read with.
    pub posted: AttachmentDescriptor,
}

impl From<AttachmentDescriptor> for MessageAttachment {
    fn from(descriptor: AttachmentDescriptor) -> Self {
        let posted = without_path(descriptor);
        let (name, mime_type) = posted.file.as_ref().map_or_else(
            || ("PNG image".to_owned(), "image/png".to_owned()),
            |file| (file.display_name.clone(), file.mime_type.clone()),
        );
        Self {
            id: posted.id.clone(),
            name,
            description: posted.alt_text.clone(),
            mime_type,
            byte_len: posted.byte_len,
            previewable: posted.may_have_thumbnail(),
            posted,
        }
    }
}

/// A path on the owning host is of no use here.
fn without_path(mut descriptor: AttachmentDescriptor) -> AttachmentDescriptor {
    if let Some(file) = &mut descriptor.file {
        file.host_path.clear();
    }
    descriptor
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
    /// Replace the history window with a latest page; does not change freshness.
    Snapshot(HistoryPage),
    /// Newly observed posts in ascending sequence order; does not change freshness.
    Appended(HistoryPage),
    /// State of a post's form as read after it changed; does not change freshness.
    Form(MessageId, QuestionStatus),
    /// A read was refused before dispatch. Retain the transcript as cached while retrying.
    Retrying,
    /// The initial snapshot or all data needed to recover through the observed head precedes this.
    Current,
    /// The daemon ended this subscription after any final history updates.
    Closed,
}

/// Independent output lanes for transcript delivery and read-only member-name invalidation.
pub struct ChannelWatchUpdates {
    /// Capacity-one transcript queue. Its receiver owns the watch lifetime.
    pub transcript: mpsc::Sender<ChannelUpdate>,
    /// First notification enables current member-name lookup. Later ones invalidate that cache.
    /// Coalesces without occupying the transcript's reserved receive slot.
    pub roster: watch::Sender<()>,
    /// Changes to the workspace's channels, absent until read. A server that can't report its
    /// catalog leaves this unchanged.
    pub channels: watch::Sender<Option<WorkspaceChannels>>,
}

/// Observe one exact channel over pinned SSH without opening a pane or marking it read.
///
/// Pass the catalog's exact runtime identity, a channel selected in that session,
/// and a dedicated `mpsc::channel(1)`. The first data update is a snapshot;
/// a retry notice can precede it. Catch-up appends only unseen posts, or
/// replaces the history window after a gap. Only `ChannelUpdate::Current`
/// marks the transcript live. Passive roster registration doesn't delay the snapshot or `Current`.
/// A true stop signal, a dropped stop sender or a closed update receiver
/// requests bounded detach. Dropping the future immediately closes its socket.
/// A typed Busy read retries at most twice in the same attachment with the
/// same bounds. Other errors end the watch without reconnecting.
///
/// `retained` names posts kept from an earlier watch whose form can still change. Those outside
/// the snapshot are read again before `ChannelUpdate::Current`.
#[allow(clippy::too_many_arguments)]
pub async fn watch_channel(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    selected: &ChannelEntry,
    retained: Vec<MessageId>,
    stop: watch::Receiver<bool>,
    updates: ChannelWatchUpdates,
) -> Result<()> {
    let ChannelWatchUpdates {
        transcript,
        roster,
        channels,
    } = updates;
    ensure!(
        transcript.max_capacity() == 1,
        "channel update queue capacity must be one"
    );
    if *stop.borrow() || stop.has_changed().is_err() || transcript.is_closed() {
        return Ok(());
    }
    let prepared = prepare_exact_session(config, pin, session)?;
    watch_registered_with_events(
        config,
        identity,
        prepared,
        stop,
        &transcript,
        async |client, lifetime| {
            let (mut observer, mut counter) = (client.fork(), client.fork());
            let end = pin!(async {
                if selected.direct {
                    native_detached(lifetime).await
                } else {
                    native_lifetime(lifetime, |event| observe_roster_event(event, &roster)).await
                }
            });
            let watching = observe_channel(client, &selected.id, &retained, &transcript, end);
            let members = async {
                if !selected.direct && role_activity(&mut observer, false).await.is_ok() {
                    roster.send_replace(());
                }
                std::future::pending::<Result<()>>().await
            };
            // Neither lane delays the transcript: it is polled first and doesn't wait on them.
            tokio::select! {
                biased;
                result = watching => result,
                result = members => result,
                result = observe_channels(&mut counter, &selected.workspace_id, &channels) => {
                    result
                }
            }
        },
    )
    .await
}

fn observe_roster_event(
    event: &bkpr_protocol::ClientEvent,
    roster: &watch::Sender<()>,
) -> Result<bool> {
    let Some(event) = event.role_event()? else {
        return Ok(false);
    };
    if event.kind == bkpr_protocol::roles::RoleEventKind::Roster {
        roster.send_replace(());
    }
    Ok(true)
}

/// The durable outcome of one post attempt. Never automatically replay `Unknown`.
#[derive(Debug)]
pub enum PostOutcome {
    /// A matching daemon receipt supplies the canonical sequence and author.
    Accepted(Box<MessageEntry>),
    /// The attempt is known not to have posted.
    Rejected(String),
    /// The selected authority is no longer available and this attempt did not post.
    AuthorityChanged(String),
    /// The channel is read-only and this attempt did not post.
    CannotPost(String),
    /// No authoritative receipt was obtained after dispatch became possible.
    Unknown(String),
}

/// What the user does with a whole form.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum QuestionDecision {
    /// Answer it.
    Answer(QuestionAnswers),
    /// Close it without an answer.
    Dismiss,
}

/// State of a form at one revision, without its questions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QuestionStatus {
    /// Backend-owned state.
    pub state: QuestionState,
    /// Revision of `state` and `author_departed`; see [`QuestionForm::revision`].
    pub revision: u64,
    /// See [`QuestionForm::author_departed`].
    pub author_departed: bool,
}

impl From<QuestionForm> for QuestionStatus {
    fn from(form: QuestionForm) -> Self {
        Self {
            state: form.state,
            revision: form.revision,
            author_departed: form.author_departed,
        }
    }
}

/// The durable outcome of one [`QuestionDecision`].
#[derive(Debug)]
pub enum QuestionOutcome {
    /// A matching daemon receipt supplies the state of the form.
    Resolved {
        /// Whether this decision was committed. Otherwise an earlier one had settled the form.
        accepted: bool,
        /// Whether anyone was woken for it. This is not delivery.
        woken: bool,
        /// The form's state at the receipt.
        status: QuestionStatus,
    },
    /// The decision is known not to have been committed.
    Rejected(String),
    /// The selected channel is or became read-only, so nothing was dispatched.
    CannotPost(String),
    /// The selected authority is no longer available and nothing was committed.
    AuthorityChanged(String),
    /// No authoritative receipt was obtained after dispatch became possible. Read the form before
    /// deciding again, and repeat an identical decision only under its original key.
    Unknown(String),
}

/// Generate a key for one user post, file upload or form decision. Store it with the original scope and payload.
///
/// Returns an error if the operating system cannot provide secure random bytes.
pub fn new_post_key() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("generating post key: {error}"))?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

/// The participants one post addresses, as the user picked them from a [`ChannelRosterEntry`] list.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PostMentions {
    /// Each addressed participant once.
    pub participants: Vec<ParticipantId>,
    /// The exact binding observed for every addressed agent; the session user has none.
    pub bindings: Vec<ChannelMentionBinding>,
    /// Sorted, disjoint byte ranges of the post's text that name them.
    pub spans: Vec<ChannelMentionSpan>,
}

/// Submit one user post, with optional resolved attachments and mentions, to the selected live
/// workspace channel.
///
/// The caller retains the key bound to the original text, attachments, mentions, spans and
/// selection. A post that mentions agents first reads the roster on the same connection, and is
/// rejected before dispatch if a picked binding is no longer current.
/// Call this only for the first attempt with a key: that check can't tell whether an earlier
/// attempt was committed.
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
    mentions: PostMentions,
    idempotency_key: String,
    deadline: Duration,
    cancelled: impl Future<Output = ()>,
) -> PostOutcome {
    if !selected.can_post || selected.direct {
        return PostOutcome::CannotPost("selected channel is read-only".to_owned());
    }
    settle(cancelled, async |progress| {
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
                mentions: mentions.participants,
                reply_to: None,
                attachments: attachment_ids,
                mention_spans: mentions.spans,
                source: None,
                acknowledge_reply: false,
                questions: Vec::new(),
            },
            bindings: mentions.bindings,
        };
        request.validate()?;
        let prepared = prepare_exact_session(config, pin, session)?;
        timeout(
            deadline,
            exchange(config, identity, prepared, None, async |client, _| {
                if !verify_post_scope(client, selected).await? {
                    *progress = Progress::Resolved(PostOutcome::CannotPost(
                        "selected channel is now read-only".to_owned(),
                    ));
                    return Ok(());
                }
                let ChannelRequest::PostUser { post, bindings, .. } = &mut request else {
                    unreachable!();
                };
                if !bindings.is_empty() {
                    let roster = channel_roster(client, selected, deadline).await?;
                    if !bindings_current(bindings, &roster) {
                        *progress =
                            Progress::Resolved(PostOutcome::Rejected(STALE_MENTION.to_owned()));
                        return Ok(());
                    }
                }
                if !post.attachment_spans.is_empty()
                    && !read_post_span_support(client, &selected.id, deadline).await?
                {
                    post.attachment_spans.clear();
                }
                let operation = Operation::Channels { request };
                let response = client
                    .request_response(&operation, MAX_ACK, || {
                        *progress = Progress::Dispatched;
                        Ok(())
                    })
                    .await?;
                let Operation::Channels {
                    request: ChannelRequest::PostUser { post, .. },
                } = operation
                else {
                    unreachable!();
                };
                *progress =
                    Progress::Resolved(post_outcome(response, &selected.id, post, &attachments));
                Ok(())
            }),
        )
        .await
        .context("foreground SSH post deadline expired")??;
        Ok(())
    })
    .await
}

const QUESTIONS_UNSUPPORTED: &str =
    "This server can't take answers here. Update Bkpr there, or reply with a message.";

/// Answer or dismiss one form as the session user, in a single dispatch.
///
/// Reads the post first on the same connection, and is rejected before dispatch if the server
/// doesn't return its form. The caller validates the answers and keeps the key bound to the
/// decision. The deadline, cancellation and receipt rules are those of [`post_channel`].
#[allow(clippy::too_many_arguments)]
pub async fn resolve_question(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    selected: &ChannelEntry,
    message_id: &MessageId,
    decision: QuestionDecision,
    idempotency_key: String,
    deadline: Duration,
    cancelled: impl Future<Output = ()>,
) -> QuestionOutcome {
    if !selected.can_post {
        return QuestionOutcome::CannotPost("selected channel is read-only".to_owned());
    }
    settle(cancelled, async |progress| {
        validate_identity(&selected.workspace_id, "workspace ID")?;
        let operation = Operation::Channels {
            request: ChannelRequest::ResolveQuestion {
                channel_id: selected.id.clone(),
                message_id: message_id.clone(),
                idempotency_key,
                action: match decision {
                    QuestionDecision::Answer(answers) => QuestionAction::Answer { answers },
                    QuestionDecision::Dismiss => QuestionAction::Dismiss {},
                },
            },
        };
        let Operation::Channels { request } = &operation else {
            unreachable!();
        };
        request.validate()?;
        let prepared = prepare_exact_session(config, pin, session)?;
        timeout(
            deadline,
            exchange(config, identity, prepared, None, async |client, _| {
                decide(client, selected, message_id, &operation, deadline, progress).await
            }),
        )
        .await
        .context("foreground SSH answer deadline expired")??;
        Ok(())
    })
    .await
}

async fn decide(
    client: &mut NativeClient<'_>,
    selected: &ChannelEntry,
    message_id: &MessageId,
    operation: &Operation,
    deadline: Duration,
    progress: &mut Progress<QuestionOutcome>,
) -> Result<()> {
    if !verify_post_scope(client, selected).await? {
        *progress = Progress::Resolved(QuestionOutcome::CannotPost(
            "selected channel is now read-only".to_owned(),
        ));
        return Ok(());
    }
    dispatch_question(
        client,
        &selected.id,
        message_id,
        operation,
        deadline,
        progress,
    )
    .await
}

async fn dispatch_question(
    client: &mut NativeClient<'_>,
    channel_id: &ChannelId,
    message_id: &MessageId,
    operation: &Operation,
    deadline: Duration,
    progress: &mut Progress<QuestionOutcome>,
) -> Result<()> {
    let response = read_channel_operation(
        client,
        &message_read(channel_id, message_id),
        deadline,
        None,
    )
    .await?;
    if project_form(response, message_id)?.is_none() {
        *progress = Progress::Resolved(QuestionOutcome::Rejected(QUESTIONS_UNSUPPORTED.to_owned()));
        return Ok(());
    }
    let response = client
        .request_response(operation, MAX_METADATA, || {
            *progress = Progress::Dispatched;
            Ok(())
        })
        .await?;
    *progress = Progress::Resolved(question_outcome(response, channel_id, message_id));
    Ok(())
}

fn question_outcome(
    response: Response,
    channel_id: &ChannelId,
    message_id: &MessageId,
) -> QuestionOutcome {
    let response = match refused(response) {
        Ok(response) => response,
        Err(outcome) => return outcome,
    };
    match native_payload(response) {
        Ok(Payload::Channels(ChannelResponse::QuestionResolved { receipt }))
            if &receipt.channel_id == channel_id && &receipt.message_id == message_id =>
        {
            QuestionOutcome::Resolved {
                accepted: receipt.accepted,
                woken: receipt.wake_count > 0,
                status: QuestionStatus {
                    state: receipt.state,
                    revision: receipt.revision,
                    author_departed: receipt.author_departed,
                },
            }
        }
        _ => QuestionOutcome::Unknown("unconfirmed native answer receipt".to_owned()),
    }
}

/// Read the current state of one exact post's form over a separate pinned connection, without marking
/// anything read. `None` means that the server returned the post without a form.
pub async fn read_question_form(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    selected: &ChannelEntry,
    message_id: &MessageId,
    deadline: Duration,
) -> Result<Option<QuestionStatus>> {
    let operation = message_read(&selected.id, message_id);
    let response = read_channels(config, pin, identity, session, &operation, deadline).await?;
    project_form(response, message_id)
}

fn message_read(channel_id: &ChannelId, message_id: &MessageId) -> Operation {
    Operation::Channels {
        request: ChannelRequest::Read {
            channel_id: channel_id.clone(),
            message_id: message_id.clone(),
            supports_file_attachments: true,
            supports_attachment_spans: true,
            supports_events: true,
            supports_questions: true,
        },
    }
}

fn project_form(
    response: ChannelResponse,
    message_id: &MessageId,
) -> Result<Option<QuestionStatus>> {
    let ChannelResponse::Message { message } = response else {
        bail!("native message read returned an unexpected response");
    };
    ensure!(
        &message.message.id == message_id,
        "native message read returned a different post"
    );
    Ok(message.question_form.map(|form| (*form).into()))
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
    let prepared = prepare_exact_session(config, pin, session)?;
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

enum Progress<O> {
    BeforeDispatch,
    Dispatched,
    Resolved(O),
}

/// The outcomes every single-dispatch mutation shares.
trait DispatchOutcome {
    fn rejected(reason: String) -> Self;
    fn authority_changed(reason: String) -> Self;
    fn unknown(reason: String) -> Self;
}

macro_rules! dispatch_outcome {
    ($($outcome:ty),*) => {$(
        impl DispatchOutcome for $outcome {
            fn rejected(reason: String) -> Self {
                Self::Rejected(reason)
            }
            fn authority_changed(reason: String) -> Self {
                Self::AuthorityChanged(reason)
            }
            fn unknown(reason: String) -> Self {
                Self::Unknown(reason)
            }
        }
    )*};
}
dispatch_outcome!(PostOutcome, QuestionOutcome);

async fn settle<O: DispatchOutcome>(
    cancelled: impl Future<Output = ()>,
    exchange: impl AsyncFnOnce(&mut Progress<O>) -> Result<()>,
) -> O {
    let mut progress = Progress::BeforeDispatch;
    let result = tokio::select! {
        biased;
        _ = cancelled => Err(anyhow::anyhow!("foreground SSH request cancelled")),
        result = exchange(&mut progress) => result,
    };
    progress.finish(result)
}

impl<O: DispatchOutcome> Progress<O> {
    fn finish(self, result: Result<()>) -> O {
        match self {
            Self::Resolved(outcome) => outcome,
            Self::BeforeDispatch => {
                let error = result.expect_err("the exchange completed without a receipt");
                let changed = error.is::<AuthorityChanged>();
                let reason = format!("{error:#}");
                if changed {
                    O::authority_changed(reason)
                } else {
                    O::rejected(reason)
                }
            }
            Self::Dispatched => {
                let error = result.expect_err("the exchange completed without a receipt");
                O::unknown(format!("{error:#}"))
            }
        }
    }
}

/// The outcome of a failure reply to a dispatched mutation, or the reply if it isn't one.
fn refused<O: DispatchOutcome>(response: Response) -> Result<Response, O> {
    if response.ok || response.result.is_some() {
        return Ok(response);
    }
    let diagnostic = response
        .error
        .unwrap_or_else(|| "native request failed".to_owned());
    Err(match response.failure {
        Some(RequestFailure::SessionClosing {
            outcome: RequestOutcome::NotDispatched,
        }) => O::authority_changed(diagnostic),
        Some(RequestFailure::Busy { .. }) => O::rejected(diagnostic),
        // An untyped error can itself be the daemon's fallback after a committed reply
        // failed to encode. It doesn't prove that nothing was committed.
        _ => O::unknown(diagnostic),
    })
}

fn post_outcome(
    response: Response,
    channel_id: &ChannelId,
    post: ChannelPost,
    attachments: &[AttachmentDescriptor],
) -> PostOutcome {
    let response = match refused(response) {
        Ok(response) => response,
        Err(outcome) => return outcome,
    };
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
        && addresses_exactly(&message, &post.mentions)
        && names_exactly(&message.mention_spans, &post.mention_spans)
        && message.reply_to.is_none()
        && message.source.is_none()
    {
        let recipients = project_recipients(&message);
        return PostOutcome::Accepted(Box::new(MessageEntry {
            author: message.author.display_name,
            text: post.text,
            attachment_spans: post.attachment_spans,
            mention_spans: message.mention_spans,
            sequence: message.sequence,
            presentation: MessagePresentation {
                id: Some(message.id),
                posted_at_ms: Some(message.posted_at_ms),
                author_identity: Some(AuthorIdentity {
                    id: message.author.id,
                    kind: message.author.kind,
                    harness: None,
                    model: None,
                }),
                recipients,
                ..MessagePresentation::default()
            },
            attachments: attachments.iter().cloned().map(Into::into).collect(),
            question_form: None,
            question_answer: None,
        }));
    }
    PostOutcome::Unknown("unconfirmed native post receipt".to_owned())
}

const STALE_MENTION: &str =
    "A mentioned agent restarted or left the channel. Pick them again from Members.";

/// Whether every picked agent still has exactly the binding it was picked with.
fn bindings_current(bindings: &[ChannelMentionBinding], roster: &[ChannelRosterEntry]) -> bool {
    bindings.iter().all(|binding| {
        roster
            .iter()
            .any(|entry| entry.binding.as_ref() == Some(binding))
    })
}

/// Whether a receipt addresses the `requested` participants and nobody else, except a Coordinator
/// the channel's own policy added after them.
fn addresses_exactly(message: &MessageSummary, requested: &[ParticipantId]) -> bool {
    let Some(rest) = message.mentions.strip_prefix(requested) else {
        return false;
    };
    match (&message.coordinator_addressee, rest) {
        (None, []) => true,
        (Some(holder), rest) => {
            holder.kind == ParticipantKind::Agent
                && !holder.id.as_ref().is_empty()
                && match rest {
                    [] => requested.contains(&holder.id),
                    [id] => &holder.id == id,
                    _ => false,
                }
        }
        _ => false,
    }
}

fn names_exactly(
    committed: &[ChannelResolvedMentionSpan],
    requested: &[ChannelMentionSpan],
) -> bool {
    committed.len() == requested.len()
        && committed.iter().zip(requested).all(|(shown, asked)| {
            (shown.start, shown.end, &shown.participant.id)
                == (asked.start, asked.end, &asked.participant_id)
        })
}

async fn verify_post_scope(client: &mut NativeClient<'_>, selected: &ChannelEntry) -> Result<bool> {
    let registry = control_payload(client.request(&Operation::Inspect, MAX_METADATA).await?)?;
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
        let response = channel_payload(client.request(&operation, MAX_METADATA).await?)?;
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

async fn read_post_span_support(
    client: &mut NativeClient<'_>,
    channel: &ChannelId,
    deadline: Duration,
) -> Result<bool> {
    let bound = HistoryBound::Latest;
    let operation = history_operation(channel, bound, SPAN_SUPPORT_PAGE_LIMIT);
    let response = read_channel_operation(client, &operation, deadline, None).await?;
    Ok(check_history(response, channel, bound, SPAN_SUPPORT_PAGE_LIMIT)?.supports_attachment_spans)
}

/// List one page in the exact workspace and live session over pinned SSH.
///
/// Pass a continuation only from a prior page of this workspace and session.
/// The deadline covers connect through detach. A typed Busy read retries at
/// most twice within that deadline. No pane view is attached.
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

fn channel_entry(channel: ChannelSummary) -> ChannelEntry {
    ChannelEntry {
        can_post: user_can_post(&channel),
        workspace_id: channel.workspace_id,
        id: channel.id,
        name: channel.name,
        direct: channel.direct,
        open_questions: channel.open_questions,
    }
}

/// Find one exact channel identity in the workspace in a single authenticated exchange.
///
/// Follows every list continuation under one deadline; neither a missing channel
/// nor an exhausted workspace list is confused with a bounded page prefix.
#[allow(clippy::too_many_arguments)]
pub async fn find_workspace_channel(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    workspace: &str,
    target: &ChannelId,
    after: Option<ChannelId>,
    deadline: Duration,
) -> Result<Option<ChannelEntry>> {
    let prepared = prepare_exact_session(config, pin, session)?;
    timeout(deadline, async move {
        let (_, found) = exchange(config, identity, prepared, None, async |client, _| {
            let mut after = after;
            loop {
                let operation = channel_list(workspace, after.clone());
                let response = read_channel_operation(client, &operation, deadline, None).await?;
                let (channels, next_after) =
                    checked_channel_list(response, workspace, after.as_ref())?;
                if let Some(found) = channels.into_iter().find(|channel| channel.id == *target) {
                    return Ok(Some(channel_entry(found)));
                }
                match next_after {
                    Some(next) => after = Some(next),
                    None => return Ok(None),
                }
            }
        })
        .await?;
        Ok::<_, anyhow::Error>(found)
    })
    .await
    .context("foreground SSH channel lookup deadline expired")?
}

/// Read the selected channel's current members over a separate pinned read connection.
///
/// Uses the exact live session and bounds the complete lookup by `deadline` and the metadata
/// budget. Members come in ID order. A binding is what a mention of that agent must carry in
/// [`PostMentions`]; reading it grants no input or posting authority.
pub async fn read_channel_roster(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    selected: &ChannelEntry,
    deadline: Duration,
) -> Result<Vec<ChannelRosterEntry>> {
    let prepared = prepare_exact_session(config, pin, session)?;
    let (_, roster) = timeout(
        deadline,
        exchange(config, identity, prepared, None, async |client, _| {
            channel_roster(client, selected, deadline).await
        }),
    )
    .await
    .context("foreground SSH channel member lookup deadline expired")??;
    Ok(roster)
}

fn roster_page(selected: &ChannelEntry, after: Option<ParticipantId>) -> Operation {
    Operation::Channels {
        request: ChannelRequest::UserRoster {
            workspace_id: selected.workspace_id.clone(),
            channel_id: Some(selected.id.clone()),
            after,
            limit: MAX_PAGE_LIMIT,
        },
    }
}

async fn channel_roster(
    client: &mut NativeClient<'_>,
    selected: &ChannelEntry,
    deadline: Duration,
) -> Result<Vec<ChannelRosterEntry>> {
    let mut roster = Vec::new();
    let mut after = None;
    let mut bytes = 0;
    loop {
        let operation = roster_page(selected, after.clone());
        let response = read_channel_operation(client, &operation, deadline, None).await?;
        let (entries, next) = checked_roster(response, after.as_ref())?;
        for entry in entries {
            bytes += entry.participant.id.as_ref().len() + entry.participant.display_name.len();
            ensure!(
                bytes <= MAX_METADATA,
                "native channel roster exceeded the metadata budget"
            );
            roster.push(entry);
        }
        let Some(next) = next else {
            return Ok(roster);
        };
        after = Some(next);
    }
}

/// Read one page for a channel selected from this exact live session over pinned SSH.
///
/// The deadline covers connect through detach. Timeout, error or cancellation
/// closes the connection. A typed Busy read retries at most twice within the
/// deadline. This neither attaches a pane view, subscribes to changes, nor
/// advances the read position.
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
            supports_events: true,
            supports_questions: true,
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

/// Verified original bytes of one channel attachment in memory.
pub struct AttachmentBytes {
    /// Exact bytes authenticated by the attachment descriptor digest.
    pub bytes: Vec<u8>,
    /// Sender's display basename, never a path.
    pub name: String,
    /// Declared media type, not a safety guarantee.
    pub mime_type: String,
    /// The descriptor the bytes were verified against, without its host path. The ID can lead
    /// to another file than the one in a post, so compare it with the posted one.
    pub found: AttachmentDescriptor,
}

/// Largest attachment file the native bulk transfer admits, inclusive.
pub const MAX_ATTACHMENT_BYTES: u64 = bulk::MAX_BYTES;

/// Cumulative bytes accepted by one bulk receiver and its exact total length.
struct ProgressWriter<W, P> {
    inner: W,
    written: u64,
    total: u64,
    progress: P,
}

impl<W, P> ProgressWriter<W, P> {
    fn new(inner: W, total: u64, progress: P) -> Self {
        Self {
            inner,
            written: 0,
            total,
            progress,
        }
    }
}

impl<W: std::io::Write, P: FnMut(u64, u64)> std::io::Write for ProgressWriter<W, P> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let count = self.inner.write(bytes)?;
        self.written += count as u64;
        (self.progress)(self.written, self.total);
        Ok(count)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Stream an attachment into a fresh private, disposable file. Verify the
/// exact session, attachment, length, ordered FIN, and SHA-256 before returning it.
/// The caller must not publish the file independently on error or cancellation.
///
/// A resolved file whose exact length exceeds `max_bytes` is rejected before any
/// bulk bytes. `progress` gets every cumulative byte count written to `destination`
/// and the exact total length. It runs on the blocking receive task; a failed
/// verification or cancelled future keeps the caller's provisional file unpublished.
#[allow(clippy::too_many_arguments)]
pub async fn download_attachment_with_progress(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    channel: &ChannelEntry,
    attachment_id: AttachmentId,
    destination: std::fs::File,
    deadline: Duration,
    max_bytes: u64,
    progress: impl FnMut(u64, u64) + Send + 'static,
) -> Result<DownloadedAttachment> {
    use std::io::Seek;
    receive_attachment(
        config,
        pin,
        identity,
        session,
        channel,
        attachment_id,
        destination,
        deadline,
        max_bytes,
        progress,
        |mut destination, found| {
            destination.rewind()?;
            let MessageAttachment {
                name, mime_type, ..
            } = found;
            Ok(DownloadedAttachment {
                file: destination,
                name,
                mime_type,
            })
        },
    )
    .await
}

/// Read an attachment into bounded process memory under the selected channel's
/// current read authority. Verifies the exact session, attachment, length,
/// ordered FIN, and SHA-256 before returning any bytes.
#[allow(clippy::too_many_arguments)]
pub async fn read_attachment(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    channel: &ChannelEntry,
    attachment_id: AttachmentId,
    deadline: Duration,
    max_bytes: u64,
) -> Result<AttachmentBytes> {
    receive_attachment(
        config,
        pin,
        identity,
        session,
        channel,
        attachment_id,
        Vec::new(),
        deadline,
        max_bytes,
        |_, _| {},
        |bytes, found| {
            Ok(AttachmentBytes {
                bytes,
                name: found.name,
                mime_type: found.mime_type,
                found: found.posted,
            })
        },
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn receive_attachment<D, T>(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    channel: &ChannelEntry,
    attachment_id: AttachmentId,
    destination: D,
    deadline: Duration,
    max_bytes: u64,
    progress: impl FnMut(u64, u64) + Send + 'static,
    finish: impl FnOnce(D, MessageAttachment) -> Result<T> + Send + 'static,
) -> Result<T>
where
    D: std::io::Write + Send + 'static,
    T: Send + 'static,
{
    use std::io::Read;
    use tokio_util::io::SyncIoBridge;

    let request = ChannelRequest::ReadFile {
        channel_id: channel.id.clone(),
        attachment_id: attachment_id.clone(),
    };
    request.validate()?;
    let prepared = prepare_exact_session(config, pin, session)?;
    let (_, received) = timeout(
        deadline,
        exchange(config, identity, prepared, None, async |client, _| {
            let mut stream = client
                .start_request(&Operation::Channels { request }, || Ok(()))
                .await?;
            let response = read_native_response(&mut stream, MAX_ACK).await?;
            let ChannelResponse::AttachmentResolved { attachment } =
                channel_payload(native_payload(response)?)?
            else {
                bail!("unexpected attachment download response");
            };
            ensure!(
                attachment.id == attachment_id,
                "unexpected download identity"
            );
            let file = (attachment.file.as_ref()).context("download omitted file metadata")?;
            ensure!(
                file.session_id == session.session_id,
                "attachment belongs to a different session"
            );
            let sha256 = file.sha256.clone();
            let total = u64::from(attachment.byte_len);
            ensure!(total <= max_bytes, "attachment exceeds the download limit");
            let mut bridge = SyncIoBridge::new(stream);
            tokio::task::spawn_blocking(move || {
                let mut destination = destination;
                let mut progress = progress;
                let digest = {
                    let mut output = ProgressWriter::new(&mut destination, total, &mut progress);
                    bkpr_protocol::bulk::receive(&mut bridge, &mut output, total)?
                };
                ensure!(bridge.read(&mut [0])? == 0, "bytes after attachment FIN");
                verify_attachment_digest(&sha256, &digest)?;
                finish(destination, attachment.into())
            })
            .await?
        }),
    )
    .await
    .context("attachment download deadline expired")??;
    Ok(received)
}

fn verify_attachment_digest(expected: &str, digest: &[u8; 32]) -> Result<()> {
    let expected = expected.as_bytes();
    ensure!(
        expected.len() == 64
            && digest.iter().enumerate().all(|(index, &byte)| {
                let hex = b"0123456789abcdef";
                expected[2 * index] == hex[usize::from(byte >> 4)]
                    && expected[2 * index + 1] == hex[usize::from(byte & 15)]
            }),
        "attachment digest differs from its descriptor"
    );
    Ok(())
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
    let prepared = prepare_exact_session(config, pin, session)?;
    let (_, response) = timeout(
        deadline,
        exchange(config, identity, prepared, None, async |client, _| {
            read_channel_operation(client, operation, deadline, None).await
        }),
    )
    .await
    .context("foreground SSH channel read deadline expired")??;
    Ok(response)
}

fn channel_payload(payload: Payload) -> Result<ChannelResponse> {
    match payload {
        Payload::Channels(response) => Ok(response),
        _ => bail!("native channel read returned a non-channel payload"),
    }
}

type WatchEnd<'a> = Pin<&'a mut (dyn Future<Output = anyhow::Error> + Send)>;

async fn observe_channel(
    client: &mut NativeClient<'_>,
    channel_id: &ChannelId,
    retained: &[MessageId],
    updates: &mpsc::Sender<ChannelUpdate>,
    end: WatchEnd<'_>,
) -> Result<()> {
    let mut delivery = WatchDelivery {
        updates,
        end,
        permit: None,
        retrying: false,
    };
    let page = watch_history(
        client,
        &mut delivery,
        channel_id,
        HistoryBound::Latest,
        MAX_PAGE_LIMIT,
    )
    .await?;
    let mut through = last_post(&page);
    let mut cursor = page.cursor.clone();
    // Change position through which history already showed every post.
    let mut covered = cursor.sequence;
    let stale: Vec<_> = (retained.iter())
        .filter(|id| !(page.messages.iter()).any(|post| post.presentation.id.as_ref() == Some(*id)))
        .cloned()
        .collect();
    delivery.send(ChannelUpdate::Snapshot(page)).await?;
    watch_forms(client, &mut delivery, channel_id, stale).await?;
    let mut awaiting_status = delivery.retrying;
    let mut history_has_more = false;
    if !awaiting_status {
        delivery.mark_current().await?;
    }

    loop {
        let previous = cursor.sequence;
        let response = delivery
            .read(
                client,
                &Operation::Channels {
                    request: ChannelRequest::Subscribe {
                        channel_id: channel_id.clone(),
                        after: Some(cursor),
                        limit: MAX_PAGE_LIMIT,
                        wait_ms: if awaiting_status { 0 } else { MAX_WAIT_MS },
                        supports_questions: true,
                    },
                },
            )
            .await?;
        let batch = project_changes(response, channel_id, previous, covered)?;
        cursor = batch.cursor;
        // A continued change page can report Active even after closure. History
        // may cover later posts, but only Subscribe settles status.
        awaiting_status = batch.more;
        let mut remaining = batch.posts;
        // A post contributes one public change. This bounds catch-up by this batch
        // even while more posts arrive, and reserves queue capacity before each read.
        while remaining != 0 {
            let page = watch_history(
                client,
                &mut delivery,
                channel_id,
                HistoryBound::After(through),
                remaining,
            )
            .await?;
            ensure!(
                page.cursor.sequence >= cursor.sequence,
                "native history predates the observed channel changes"
            );
            let count = page.messages.len() as u16;
            if !covers_posts(&page, through, remaining) {
                let page = watch_history(
                    client,
                    &mut delivery,
                    channel_id,
                    HistoryBound::Latest,
                    MAX_PAGE_LIMIT,
                )
                .await?;
                ensure!(
                    page.cursor.sequence >= cursor.sequence,
                    "native replacement history predates the observed channel changes"
                );
                through = last_post(&page);
                covered = page.cursor.sequence;
                history_has_more = false;
                delivery.send(ChannelUpdate::Snapshot(page)).await?;
                break;
            }
            through = last_post(&page);
            remaining -= count;
            history_has_more = page.next_after.is_some();
            if !history_has_more {
                // This history snapshot covers every post through its own cursor, including
                // commits after the subscription reply. It doesn't show what changed in earlier
                // forms meanwhile, so the subscription still resumes from its own cursor.
                covered = page.cursor.sequence;
            }
            delivery.send(ChannelUpdate::Appended(page)).await?;
        }
        watch_forms(client, &mut delivery, channel_id, batch.forms).await?;
        if batch.closed {
            delivery.send(ChannelUpdate::Closed).await?;
            return Ok(());
        }
        // A capped history page can advertise posts beyond this Subscribe batch.
        // Renew from the change cursor, not the newer cursor of uncovered history.
        if delivery.retrying && !awaiting_status && !history_has_more {
            delivery.mark_current().await?;
        }
    }
}

struct WatchDelivery<'a> {
    updates: &'a mpsc::Sender<ChannelUpdate>,
    end: WatchEnd<'a>,
    permit: Option<mpsc::Permit<'a, ChannelUpdate>>,
    retrying: bool,
}

impl WatchDelivery<'_> {
    async fn while_attached<F: Future>(&mut self, work: F) -> Result<F::Output> {
        tokio::select! {
            biased;
            error = self.end.as_mut() => Err(error),
            result = work => Ok(result),
        }
    }

    async fn reserve(&mut self) -> Result<()> {
        if self.permit.is_none() {
            let updates = self.updates;
            self.permit = Some(
                self.while_attached(updates.reserve())
                    .await?
                    .context("channel observer closed")?,
            );
        }
        Ok(())
    }

    async fn read(
        &mut self,
        client: &mut NativeClient<'_>,
        operation: &Operation,
    ) -> Result<ChannelResponse> {
        read_channel_operation(client, operation, CHANNEL_WATCH_IO_TIMEOUT, Some(self)).await
    }

    async fn request(
        &mut self,
        client: &mut NativeClient<'_>,
        operation: &Operation,
    ) -> Result<Payload> {
        let mut stream = self
            .while_attached(client.start_request(operation, || Ok(())))
            .await??;
        watch_receipt(
            self.end.as_mut(),
            read_native_response(&mut stream, MAX_METADATA),
        )
        .await
    }

    async fn wait_to_retry(&mut self, delay: Duration) -> Result<()> {
        if !self.retrying {
            self.send(ChannelUpdate::Retrying).await?;
            self.retrying = true;
        }
        self.while_attached(tokio::time::sleep(delay)).await
    }

    async fn send(&mut self, update: ChannelUpdate) -> Result<()> {
        if self.permit.is_some() {
            self.while_attached(std::future::ready(())).await?;
        } else {
            self.reserve().await?;
        }
        self.permit.take().expect("reserved update").send(update);
        Ok(())
    }

    async fn mark_current(&mut self) -> Result<()> {
        self.send(ChannelUpdate::Current).await?;
        self.retrying = false;
        Ok(())
    }
}

async fn watch_receipt(
    end: impl Future<Output = anyhow::Error>,
    receipt: impl Future<Output = Result<Response>>,
) -> Result<Payload> {
    let mut receipt = pin!(receipt);
    tokio::select! {
        biased;
        error = end => {
            // Only a flushed request's receipt may supply authority evidence here.
            if !error.is::<AuthorityChanged>()
                && let Some(Ok(response)) = receipt.as_mut().now_or_never()
                && let Err(refusal) = native_payload(response)
                && refusal.is::<AuthorityChanged>()
            {
                return Err(refusal);
            }
            Err(error)
        }
        response = &mut receipt => native_payload(response?),
    }
}

async fn read_channel_operation(
    client: &mut NativeClient<'_>,
    operation: &Operation,
    request_timeout: Duration,
    mut delivery: Option<&mut WatchDelivery<'_>>,
) -> Result<ChannelResponse> {
    let mut delays = CHANNEL_BUSY_DELAYS.into_iter();
    loop {
        if let Some(watch) = delivery.as_deref_mut() {
            watch.reserve().await?;
        }
        let result = timeout(request_timeout, async {
            match delivery.as_deref_mut() {
                Some(watch) => watch.request(client, operation).await,
                None => client.request(operation, MAX_METADATA).await,
            }
        })
        .await
        .context("foreground SSH channel request deadline expired")?;
        match result {
            Err(error) if NativeRejection::is_busy(&error) => {
                let Some(delay) = delays.next() else {
                    return Err(error);
                };
                match delivery.as_deref_mut() {
                    Some(watch) => watch.wait_to_retry(delay).await?,
                    None => tokio::time::sleep(delay).await,
                }
            }
            result => return channel_payload(result?),
        }
    }
}

async fn watch_history(
    client: &mut NativeClient<'_>,
    delivery: &mut WatchDelivery<'_>,
    channel_id: &ChannelId,
    bound: HistoryBound,
    limit: u16,
) -> Result<HistoryPage> {
    let response = delivery
        .read(client, &history_operation(channel_id, bound, limit))
        .await?;
    project_history(response, channel_id, bound, limit)
}

async fn watch_forms(
    client: &mut NativeClient<'_>,
    delivery: &mut WatchDelivery<'_>,
    channel_id: &ChannelId,
    changed: Vec<MessageId>,
) -> Result<()> {
    for id in changed {
        let response = delivery
            .read(client, &message_read(channel_id, &id))
            .await?;
        if let Some(form) = project_form(response, &id)? {
            delivery.send(ChannelUpdate::Form(id, form)).await?;
        }
    }
    Ok(())
}

/// Follow the forms waiting in `workspace`, and which of its channels take posts, until the watch
/// ends.
///
/// The catalog lists every workspace of the session. A server that refuses its first page, such as
/// an older one, is left alone. Later a failure ends the watch, as the last count would go stale.
async fn observe_channels(
    client: &mut NativeClient<'_>,
    workspace: &str,
    updates: &watch::Sender<Option<WorkspaceChannels>>,
) -> Result<()> {
    let mut known = WorkspaceChannels::default();
    let mut state = CatalogState::Snapshot(None);
    let mut read = false;
    loop {
        let request = match &state {
            CatalogState::Snapshot(after) => ChannelRequest::CatalogSnapshot {
                after: after.clone(),
                limit: MAX_PAGE_LIMIT,
            },
            CatalogState::Changes { after, more } => ChannelRequest::CatalogSubscribe {
                after: after.clone(),
                limit: MAX_PAGE_LIMIT,
                wait_ms: if *more { 0 } else { MAX_WAIT_MS },
            },
        };
        let response = match read_catalog(client, &Operation::Channels { request }).await {
            Ok(response) => response,
            Err(_) if !read => return std::future::pending().await,
            Err(error) => return Err(error.context("following the channels")),
        };
        read = true;
        state = match (state, response) {
            (
                CatalogState::Snapshot(previous),
                ChannelResponse::CatalogSnapshot {
                    channels,
                    cursor,
                    next_after,
                },
            ) => {
                let position = |page: &ChannelCatalogPage| {
                    (page.workspace_id.clone(), page.channel_id.clone())
                };
                ensure!(
                    previous.as_ref().is_none_or(|page| page.cursor == cursor)
                        && next_after.as_ref().is_none_or(|next| {
                            next.cursor == cursor
                                && previous
                                    .as_ref()
                                    .is_none_or(|page| position(next) > position(page))
                        }),
                    "native channel catalog page did not advance at its baseline"
                );
                for channel in channels {
                    known.take(workspace, channel);
                }
                match next_after {
                    Some(next) => CatalogState::Snapshot(Some(next)),
                    None => {
                        updates.send_if_modified(|shown| publish(shown, &known));
                        CatalogState::Changes {
                            after: cursor,
                            more: false,
                        }
                    }
                }
            }
            (
                CatalogState::Changes { after, .. },
                ChannelResponse::CatalogChanges {
                    cursor,
                    changes,
                    more,
                },
            ) => {
                ensure!(
                    cursor.store_id == after.store_id
                        && (cursor.sequence > after.sequence
                            || cursor == after && changes.is_empty() && !more),
                    "native channel catalog changes did not advance"
                );
                for change in changes {
                    match change {
                        ChannelCatalogChange::Upsert { channel } => {
                            known.take(workspace, channel);
                        }
                        ChannelCatalogChange::WorkspaceClosed { workspace_id } => {
                            if workspace_id == workspace {
                                known = WorkspaceChannels::default();
                            }
                        }
                    }
                }
                updates.send_if_modified(|shown| publish(shown, &known));
                CatalogState::Changes {
                    after: cursor,
                    more,
                }
            }
            (_, ChannelResponse::CatalogReset {}) => {
                known = WorkspaceChannels::default();
                CatalogState::Snapshot(None)
            }
            _ => bail!("native channel catalog returned an unexpected response"),
        };
    }
}

enum CatalogState {
    Snapshot(Option<ChannelCatalogPage>),
    Changes {
        after: ChannelCatalogCursor,
        more: bool,
    },
}

impl WorkspaceChannels {
    fn take(&mut self, workspace: &str, channel: ChannelSummary) {
        if channel.workspace_id != workspace {
            self.open_forms.remove(&channel.id);
            self.can_post.remove(&channel.id);
            return;
        }
        (self.can_post).insert(channel.id.clone(), user_can_post(&channel));
        match channel.open_questions {
            Some(open) => self.open_forms.insert(channel.id, open),
            None => self.open_forms.remove(&channel.id),
        };
    }
}

fn publish(shown: &mut Option<WorkspaceChannels>, known: &WorkspaceChannels) -> bool {
    let changed = shown.as_ref() != Some(known);
    if changed {
        *shown = Some(known.clone());
    }
    changed
}

/// Read a catalog page, waiting out any shortage of subscription slots: nothing but a count that
/// stays as it was depends on it.
async fn read_catalog(
    client: &mut NativeClient<'_>,
    operation: &Operation,
) -> Result<ChannelResponse> {
    let mut delay = CATALOG_BUSY_DELAY;
    loop {
        let result = timeout(
            CHANNEL_WATCH_IO_TIMEOUT,
            client.request(operation, MAX_METADATA),
        )
        .await
        .context("foreground SSH channel catalog deadline expired")?;
        match result {
            Err(error) if NativeRejection::is_busy(&error) => {
                tokio::time::sleep(delay).await;
                delay = delay.saturating_mul(2).min(MAX_CATALOG_BUSY_DELAY);
            }
            result => return channel_payload(result?),
        }
    }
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
    /// Posts after the covered position.
    posts: u16,
    /// Posts whose form changed, each once.
    forms: Vec<MessageId>,
    more: bool,
    closed: bool,
}

fn project_changes(
    response: ChannelResponse,
    channel_id: &ChannelId,
    mut previous: u64,
    covered: u64,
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
    let mut forms = Vec::new();
    for change in changes {
        ensure!(
            change.sequence > previous && change.sequence <= cursor.sequence,
            "native subscription returned changes outside the cursor bounds"
        );
        previous = change.sequence;
        match change.kind {
            ChannelChangeKind::Post if change.sequence > covered => posts += 1,
            ChannelChangeKind::Question => {
                let id = (change.message_id)
                    .context("native subscription omitted the post of a changed form")?;
                if !forms.contains(&id) {
                    forms.push(id);
                }
            }
            _ => {}
        }
    }
    ensure!(
        !more || cursor.sequence == previous,
        "native subscription cursor skipped changes beyond its page"
    );
    Ok(ChangeBatch {
        cursor,
        posts,
        forms,
        more,
        closed,
    })
}

fn user_can_post(channel: &ChannelSummary) -> bool {
    !channel.direct && channel.role_thread.is_none_or(|thread| !thread.archived)
}

fn checked_roster(
    response: ChannelResponse,
    after: Option<&ParticipantId>,
) -> Result<(Vec<ChannelRosterEntry>, Option<ParticipantId>)> {
    let ChannelResponse::UserRoster {
        participants,
        next_after,
    } = response
    else {
        bail!("native channel member lookup returned an unexpected response");
    };
    ensure!(
        participants.len() <= usize::from(MAX_PAGE_LIMIT),
        "native channel member list exceeded the requested page size"
    );
    let mut previous = after;
    for entry in &participants {
        let id = &entry.participant.id;
        ensure!(
            previous.is_none_or(|previous| previous < id),
            "native channel member list did not advance in ID order"
        );
        previous = Some(id);
    }
    ensure!(
        next_after.as_ref().is_none_or(|id| {
            participants
                .last()
                .is_some_and(|last| &last.participant.id == id)
        }),
        "native channel member list continuation did not match the page boundary"
    );
    Ok((participants, next_after))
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
        channels: channels.into_iter().map(channel_entry).collect(),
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

fn project_recipients(message: &MessageSummary) -> Vec<MessageRecipient> {
    message
        .mentions
        .iter()
        .map(|id| {
            let coordinator = message
                .coordinator_addressee
                .as_ref()
                .filter(|holder| holder.kind == ParticipantKind::Agent && &holder.id == id);
            let named = coordinator.or_else(|| {
                message
                    .mention_spans
                    .iter()
                    .map(|span| &span.participant)
                    .find(|participant| &participant.id == id)
            });
            MessageRecipient {
                id: id.clone(),
                name_at_commit: named.map(|participant| participant.display_name.clone()),
                coordinator: coordinator.is_some(),
            }
        })
        .collect()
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
            .map(|entry| {
                let recipients = project_recipients(&entry.message);
                MessageEntry {
                    author: entry.message.author.display_name,
                    text: entry.text,
                    attachment_spans: entry.attachment_spans,
                    mention_spans: entry.message.mention_spans,
                    sequence: entry.message.sequence,
                    presentation: MessagePresentation {
                        id: Some(entry.message.id),
                        posted_at_ms: Some(entry.message.posted_at_ms),
                        intent: entry.message.intent,
                        reply_to: entry.message.reply_to,
                        has_source: entry.message.source.is_some(),
                        coordinator: entry.message.role.as_ref().is_some_and(|role| {
                            role.role == bkpr_protocol::roles::WorkspaceRole::Coordinator
                        }),
                        author_identity: Some(AuthorIdentity {
                            id: entry.message.author.id,
                            kind: entry.message.author.kind,
                            harness: entry.author_harness,
                            model: entry.author_model,
                        }),
                        recipients,
                    },
                    attachments: entry.attachments.into_iter().map(Into::into).collect(),
                    question_form: entry.question_form,
                    question_answer: entry.question_answer,
                }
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
        ChannelChange, ChannelSummary, MembershipMode, MessageId, Participant, ParticipantId,
        ParticipantKind,
    };

    #[test]
    fn bulk_progress_reports_cumulative_written_bytes() {
        use std::io::Cursor;

        let content = vec![0x5a; bulk::CHUNK_BYTES + 5];
        let total = content.len() as u64;
        let mut wire = Vec::new();
        bulk::send(&mut content.as_slice(), &mut wire, total, |_| Ok(())).unwrap();
        let mut wire = Cursor::new(wire);
        let mut output = Vec::new();
        let mut seen = Vec::new();
        {
            let mut writer =
                ProgressWriter::new(&mut output, total, |written, len| seen.push((written, len)));
            let digest = bulk::receive(&mut wire, &mut writer, total).unwrap();
            assert_eq!(digest, <[u8; 32]>::from(Sha256::digest(&content)));
        }
        assert_eq!(output, content);
        assert_eq!(seen.len(), 2);
        assert_eq!(
            seen,
            vec![(bulk::CHUNK_BYTES as u64, total), (total, total)]
        );
    }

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
                    open_questions: None,
                    question_change: 0,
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

    const WATCH_CHANNEL: &str = "desk";

    fn subscribe_after(sequence: u64, wait_ms: u32) -> Operation {
        let channel_id = ChannelId(WATCH_CHANNEL.into());
        Operation::Channels {
            request: ChannelRequest::Subscribe {
                channel_id: channel_id.clone(),
                after: Some(ChannelCursor {
                    channel_id,
                    sequence,
                }),
                limit: MAX_PAGE_LIMIT,
                wait_ms,
                supports_questions: true,
            },
        }
    }

    fn history_read(bound: HistoryBound, limit: u16) -> Operation {
        history_operation(&ChannelId(WATCH_CHANNEL.into()), bound, limit)
    }

    fn history_reply(sequence: u64, posts: &[u64], next_after: Option<u64>) -> Response {
        let mut page = history(WATCH_CHANNEL, posts, None, next_after);
        let ChannelResponse::History { cursor, .. } = &mut page else {
            unreachable!();
        };
        cursor.sequence = sequence;
        read_success(page)
    }

    fn read_success(payload: ChannelResponse) -> Response {
        Response {
            version: bkpr_protocol::PROTOCOL_VERSION,
            ok: true,
            result: Some(Payload::Channels(payload)),
            error: None,
            failure: None,
        }
    }

    fn read_rejection(failure: Option<RequestFailure>) -> Response {
        Response {
            version: bkpr_protocol::PROTOCOL_VERSION,
            ok: false,
            result: None,
            error: Some("channel store busy".into()),
            failure,
        }
    }

    fn busy() -> Response {
        read_rejection(Some(RequestFailure::Busy {
            target_id: "channel-store".into(),
        }))
    }

    async fn channel_script<T>(
        steps: impl IntoIterator<Item = (Operation, Response)>,
        work: impl AsyncFnOnce(&mut NativeClient<'_>) -> T,
    ) -> T {
        use bkpr_protocol::{ClientAuthority, wire};
        use std::future::poll_fn;
        use tokio::io::AsyncReadExt as _;
        use tokio_util::compat::{FuturesAsyncReadCompatExt as _, TokioAsyncReadCompatExt as _};

        let (socket, peer) = tokio::io::duplex(MAX_METADATA);
        let (opens, inbound) = mpsc::channel(1);
        let mux = yamux::Connection::new(socket.compat(), Default::default(), yamux::Mode::Client);
        let mut peer =
            yamux::Connection::new(peer.compat(), Default::default(), yamux::Mode::Server);
        let authority = ClientAuthority {
            client_id: "observer".into(),
            token: "fixture".into(),
        };
        let mut client = NativeClient {
            opens: &opens,
            codec: wire::Codec::new(),
            framed: Vec::new(),
            authority: &authority,
        };
        let mut script = steps.into_iter();
        let serve = async {
            let mut codec = wire::Codec::new();
            let mut frame = Vec::new();
            loop {
                let stream = poll_fn(|cx| peer.poll_next_inbound(cx))
                    .await
                    .unwrap()
                    .unwrap();
                let (expected, response) = script.next().expect("unexpected native request");
                let mut stream = stream.compat();
                let mut header = [0; wire::HEADER_LEN];
                stream.read_exact(&mut header).await.unwrap();
                let len =
                    wire::frame_payload_len(&header, wire::Kind::Request, MAX_METADATA).unwrap();
                let mut bytes = vec![0; len];
                stream.read_exact(&mut bytes).await.unwrap();
                let Operation::Client { request, .. } =
                    wire::decode_request(&bytes).unwrap().operation
                else {
                    panic!("expected an authenticated request");
                };
                match (*request, expected) {
                    (
                        Operation::Channels { request },
                        Operation::Channels { request: expected },
                    ) => {
                        assert_eq!(request, expected);
                    }
                    (Operation::Roles { request }, Operation::Roles { request: expected }) => {
                        assert_eq!(request, expected);
                    }
                    (Operation::Inspect, Operation::Inspect) => {}
                    (actual, expected) => {
                        panic!("unexpected native operation {actual:?}; expected {expected:?}")
                    }
                }
                frame.clear();
                wire::write_frame(
                    &mut frame,
                    wire::Kind::Response,
                    codec.encode_response(&response).unwrap(),
                )
                .unwrap();
                stream.write_all(&frame).await.unwrap();
                stream.flush().await.unwrap();
            }
        };
        let result = timeout(Duration::from_secs(3), async {
            tokio::select! {
                result = work(&mut client) => result,
                result = crate::drive_mux(mux, inbound) => panic!("native client ended: {result:?}"),
                () = serve => unreachable!(),
            }
        })
        .await
        .expect("channel exchange failed to stop");
        assert!(
            script.next().is_none(),
            "channel exchange ended before the script"
        );
        result
    }

    async fn watch_script(
        steps: impl IntoIterator<Item = (Operation, Response)>,
    ) -> Vec<ChannelUpdate> {
        rewatch_script(steps, Vec::new()).await
    }

    /// A watch that retains the posts `retained` from an earlier one.
    async fn rewatch_script(
        steps: impl IntoIterator<Item = (Operation, Response)>,
        retained: Vec<MessageId>,
    ) -> Vec<ChannelUpdate> {
        channel_script(steps, async |client| {
            let (updates, mut inbox) = mpsc::channel(1);
            let channel_id = ChannelId(WATCH_CHANNEL.into());
            let observe = async move {
                let end = pin!(std::future::pending());
                observe_channel(client, &channel_id, &retained, &updates, end).await
            };
            let receive = async {
                let mut received = Vec::new();
                while let Some(update) = inbox.recv().await {
                    received.push(update);
                }
                received
            };
            let (result, received) = tokio::join!(observe, receive);
            result.unwrap();
            received
        })
        .await
    }

    #[tokio::test(start_paused = true)]
    async fn subscription_retries_only_typed_busy_at_the_same_cursor_and_within_budget() {
        let malformed = Response {
            result: Some(Payload::Control(serde_json::Value::Null)),
            ..busy()
        };
        let session_closing = read_rejection(Some(RequestFailure::SessionClosing {
            outcome: RequestOutcome::NotDispatched,
        }));
        for (responses, authority_changed) in [
            (vec![read_rejection(None)], false),
            (vec![busy(), read_rejection(None)], false),
            (vec![busy(), busy(), busy()], false),
            (vec![malformed], false),
            (vec![session_closing], true),
        ] {
            let steps = responses
                .into_iter()
                .map(|response| (subscribe_after(17, MAX_WAIT_MS), response));
            let error = channel_script(steps, async |client| {
                read_channel_operation(
                    client,
                    &subscribe_after(17, MAX_WAIT_MS),
                    CHANNEL_WATCH_IO_TIMEOUT,
                    None,
                )
                .await
                .unwrap_err()
            })
            .await;
            assert_eq!(error.is::<AuthorityChanged>(), authority_changed);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn empty_channel_recovery_marks_current_after_the_snapshot() {
        use ChannelSubscriptionStatus::{Active, Closed};
        use ChannelUpdate::{Closed as WatchClosed, Current, Retrying, Snapshot};

        let received = watch_script([
            (history_read(HistoryBound::Latest, MAX_PAGE_LIMIT), busy()),
            (
                history_read(HistoryBound::Latest, MAX_PAGE_LIMIT),
                history_reply(10, &[5], None),
            ),
            (subscribe_after(10, 0), busy()),
            (
                subscribe_after(10, 0),
                read_success(changes(WATCH_CHANNEL, 12, &[], false, Active)),
            ),
            (
                subscribe_after(12, MAX_WAIT_MS),
                read_success(changes(WATCH_CHANNEL, 12, &[], false, Closed)),
            ),
        ])
        .await;
        let [Retrying, Snapshot(page), Current, WatchClosed] = received.as_slice() else {
            panic!("unexpected watch updates: {received:?}");
        };
        assert_eq!(last_post(page), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn initial_busy_retains_snapshot_without_announcing_a_closed_channel_current() {
        use ChannelSubscriptionStatus::Closed;
        let received = watch_script([
            (history_read(HistoryBound::Latest, MAX_PAGE_LIMIT), busy()),
            (
                history_read(HistoryBound::Latest, MAX_PAGE_LIMIT),
                history_reply(10, &[5], None),
            ),
            (
                subscribe_after(10, 0),
                read_success(changes(WATCH_CHANNEL, 10, &[], false, Closed)),
            ),
        ])
        .await;
        assert!(matches!(
            received.as_slice(),
            [
                ChannelUpdate::Retrying,
                ChannelUpdate::Snapshot(_),
                ChannelUpdate::Closed
            ]
        ));
    }

    #[tokio::test]
    async fn lifetime_eof_discards_a_buffered_closed_receipt_but_preserves_typed_retirement() {
        use bkpr_protocol::{RequestAuthorityLoss, wire};
        let closed = read_success(changes(
            WATCH_CHANNEL,
            4,
            &[],
            false,
            ChannelSubscriptionStatus::Closed,
        ));
        let retired = || {
            read_rejection(Some(RequestFailure::AuthorityChanged {
                reason: RequestAuthorityLoss::AttachmentRetired,
            }))
        };
        for (response, positive_detach, expected) in [
            (closed, false, "native watch lifetime closed"),
            (retired(), false, "native attachment was revoked"),
            (retired(), true, "native takeover event"),
        ] {
            let (mut peer, mut receipt) = tokio::io::duplex(MAX_ACK);
            let mut codec = wire::Codec::new();
            let frame = wire::encode_frame(
                wire::Kind::Response,
                codec.encode_response(&response).unwrap(),
            )
            .unwrap();
            peer.write_all(&frame).await.unwrap();
            let end = if positive_detach {
                AuthorityChanged("native takeover event").into()
            } else {
                anyhow::anyhow!("native watch lifetime closed")
            };
            let error = watch_receipt(
                std::future::ready(end),
                read_native_response(&mut receipt, MAX_ACK),
            )
            .await
            .unwrap_err();
            assert_eq!(error.to_string(), expected);
            assert_eq!(
                error.is::<AuthorityChanged>(),
                expected != "native watch lifetime closed"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn recovery_survives_metadata_continuations_and_distinct_retry_budgets() {
        use ChannelChangeKind::{Post, Settings};
        use ChannelSubscriptionStatus::{Active, Closed};
        use ChannelUpdate::{Appended, Closed as WatchClosed, Current, Retrying, Snapshot};

        let metadata_page = |after| {
            let head = after + u64::from(MAX_PAGE_LIMIT);
            let metadata: Vec<_> = (after + 1..=head).map(|seq| (seq, Settings)).collect();
            read_success(changes(WATCH_CHANNEL, head, &metadata, true, Active))
        };
        let first = 10;
        let second = first + u64::from(MAX_PAGE_LIMIT);
        let third = second + u64::from(MAX_PAGE_LIMIT);
        let head = third + 1;
        let received = watch_script([
            (
                history_read(HistoryBound::Latest, MAX_PAGE_LIMIT),
                history_reply(first, &[5], None),
            ),
            (subscribe_after(first, MAX_WAIT_MS), busy()),
            (subscribe_after(first, MAX_WAIT_MS), busy()),
            (subscribe_after(first, MAX_WAIT_MS), metadata_page(first)),
            (subscribe_after(second, 0), busy()),
            (subscribe_after(second, 0), busy()),
            (subscribe_after(second, 0), metadata_page(second)),
            (
                subscribe_after(third, 0),
                read_success(changes(WATCH_CHANNEL, head, &[(head, Post)], false, Active)),
            ),
            (
                history_read(HistoryBound::After(5), 1),
                history_reply(head, &[6], None),
            ),
            (
                subscribe_after(head, MAX_WAIT_MS),
                read_success(changes(WATCH_CHANNEL, head, &[], false, Closed)),
            ),
        ])
        .await;
        let [
            Snapshot(_),
            Current,
            Retrying,
            Appended(page),
            Current,
            WatchClosed,
        ] = received.as_slice()
        else {
            panic!("unexpected watch updates: {received:?}");
        };
        assert_eq!(last_post(page), 6);
    }

    #[tokio::test(start_paused = true)]
    async fn history_shortcuts_must_confirm_status_after_a_continued_change_page() {
        use ChannelChangeKind::{Post, Settings};
        use ChannelSubscriptionStatus::{Active, Closed};
        use ChannelUpdate::{Appended, Closed as WatchClosed, Current, Retrying, Snapshot};

        let start = 10;
        let first_page = start + u64::from(MAX_PAGE_LIMIT);
        let head = first_page + 3;
        let first_changes: Vec<_> = (start + 1..=first_page)
            .map(|sequence| {
                let kind = if sequence <= start + 2 {
                    Post
                } else {
                    Settings
                };
                (sequence, kind)
            })
            .collect();

        for replace in [false, true] {
            let retained: &[u64] = if replace { &[7] } else { &[6, 7] };
            let steps = [
                (
                    history_read(HistoryBound::Latest, MAX_PAGE_LIMIT),
                    history_reply(start, &[5], None),
                ),
                (subscribe_after(start, MAX_WAIT_MS), busy()),
                (
                    subscribe_after(start, MAX_WAIT_MS),
                    read_success(changes(
                        WATCH_CHANNEL,
                        first_page,
                        &first_changes,
                        true,
                        Active,
                    )),
                ),
                (
                    history_read(HistoryBound::After(5), 2),
                    history_reply(head, retained, None),
                ),
            ];
            let replacement = replace.then(|| {
                (
                    history_read(HistoryBound::Latest, MAX_PAGE_LIMIT),
                    history_reply(head, retained, None),
                )
            });
            // Only metadata follows the first change page. History covers all posts at head,
            // but not the forms that changed since, so the subscription goes on from its page.
            let final_status = (
                subscribe_after(first_page, 0),
                read_success(changes(
                    WATCH_CHANNEL,
                    head,
                    &[(head, Settings)],
                    false,
                    Closed,
                )),
            );
            let received =
                watch_script(steps.into_iter().chain(replacement).chain([final_status])).await;
            let [Snapshot(_), Current, Retrying, history, WatchClosed] = received.as_slice() else {
                panic!("unexpected watch updates: {received:?}");
            };
            let page = match (replace, history) {
                (false, Appended(page)) | (true, Snapshot(page)) => page,
                _ => panic!("unexpected catch-up: {history:?}"),
            };
            assert!(
                page.messages
                    .iter()
                    .map(|post| post.sequence)
                    .eq(retained.iter().copied())
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn byte_limited_catch_up_queues_every_page_before_current_or_closed() {
        use ChannelChangeKind::Post;
        use ChannelSubscriptionStatus::{Active, Closed};
        use ChannelUpdate::{Appended, Closed as WatchClosed, Current, Retrying, Snapshot};

        for status in [Active, Closed] {
            let steps = [
                (
                    history_read(HistoryBound::Latest, MAX_PAGE_LIMIT),
                    history_reply(10, &[5], None),
                ),
                (
                    subscribe_after(10, MAX_WAIT_MS),
                    read_success(changes(
                        WATCH_CHANNEL,
                        13,
                        &[(11, Post), (12, Post), (13, Post)],
                        false,
                        status,
                    )),
                ),
                (history_read(HistoryBound::After(5), 3), busy()),
                (
                    history_read(HistoryBound::After(5), 3),
                    history_reply(13, &[6], Some(6)),
                ),
                (history_read(HistoryBound::After(6), 2), busy()),
                (
                    history_read(HistoryBound::After(6), 2),
                    history_reply(14, &[7, 8], None),
                ),
            ];
            let final_poll = (status == Active).then(|| {
                (
                    subscribe_after(13, MAX_WAIT_MS),
                    read_success(changes(WATCH_CHANNEL, 14, &[], false, Closed)),
                )
            });
            let received = watch_script(steps.into_iter().chain(final_poll)).await;
            let [
                Snapshot(_),
                Current,
                Retrying,
                Appended(first),
                Appended(second),
                tail @ ..,
            ] = received.as_slice()
            else {
                panic!("unexpected watch updates: {received:?}");
            };
            assert_eq!(last_post(first), 6);
            assert_eq!(
                second
                    .messages
                    .iter()
                    .map(|post| post.sequence)
                    .collect::<Vec<_>>(),
                [7, 8]
            );
            match status {
                Active => assert!(matches!(tail, [Current, WatchClosed])),
                Closed => assert!(matches!(tail, [WatchClosed])),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn capped_history_keeps_recovery_pending_beyond_the_subscription_batch() {
        use ChannelChangeKind::Post;
        use ChannelSubscriptionStatus::{Active, Closed};
        use ChannelUpdate::{Appended, Closed as WatchClosed, Current, Retrying, Snapshot};

        let received = watch_script([
            (
                history_read(HistoryBound::Latest, MAX_PAGE_LIMIT),
                history_reply(10, &[5], None),
            ),
            (subscribe_after(10, MAX_WAIT_MS), busy()),
            (
                subscribe_after(10, MAX_WAIT_MS),
                read_success(changes(WATCH_CHANNEL, 11, &[(11, Post)], false, Active)),
            ),
            (
                history_read(HistoryBound::After(5), 1),
                history_reply(12, &[6], Some(6)),
            ),
            (
                subscribe_after(11, MAX_WAIT_MS),
                read_success(changes(WATCH_CHANNEL, 11, &[], false, Active)),
            ),
            (
                subscribe_after(11, MAX_WAIT_MS),
                read_success(changes(WATCH_CHANNEL, 12, &[(12, Post)], false, Active)),
            ),
            (
                history_read(HistoryBound::After(6), 1),
                history_reply(12, &[7], None),
            ),
            (
                subscribe_after(12, MAX_WAIT_MS),
                read_success(changes(WATCH_CHANNEL, 12, &[], false, Closed)),
            ),
        ])
        .await;
        let [
            Snapshot(_),
            Current,
            Retrying,
            Appended(first),
            Appended(second),
            Current,
            WatchClosed,
        ] = received.as_slice()
        else {
            panic!("unexpected watch updates: {received:?}");
        };
        assert_eq!((last_post(first), last_post(second)), (6, 7));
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
            Some(RequestFailure::AuthorityChanged {
                reason: bkpr_protocol::RequestAuthorityLoss::AttachmentRetired,
            }),
        ] {
            assert!(matches!(
                post_outcome(
                    response(failure),
                    &channel,
                    written("exact text", vec![]),
                    &[]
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
                written("exact text", vec![]),
                &[],
            ),
            PostOutcome::AuthorityChanged(_)
        ));
    }

    fn written(text: &str, attachment_spans: Vec<ChannelAttachmentSpan>) -> ChannelPost {
        ChannelPost {
            attachment_spans,
            idempotency_key: "key".into(),
            text: text.into(),
            intent: Default::default(),
            mentions: Vec::new(),
            reply_to: None,
            attachments: Vec::new(),
            mention_spans: Vec::new(),
            source: None,
            acknowledge_reply: false,
            questions: Vec::new(),
        }
    }

    #[test]
    fn a_mention_receipt_must_address_and_name_exactly_who_was_picked() {
        let channel = ChannelId("selected".into());
        let agent = |id: &str| Participant {
            id: ParticipantId(id.into()),
            kind: ParticipantKind::Agent,
            display_name: "Mira".into(),
        };
        let (picked, other) = (agent("picked"), agent("other"));
        let mut post = written("@Mira look", vec![]);
        post.mentions = vec![picked.id.clone()];
        post.mention_spans = vec![ChannelMentionSpan {
            start: 0,
            end: 5,
            participant_id: picked.id.clone(),
        }];
        let ChannelResponse::History { mut messages, .. } =
            history(channel.as_ref(), &[7], None, None)
        else {
            unreachable!();
        };
        let mut message = messages.pop().unwrap().message;
        message.mentions = post.mentions.clone();
        message.mention_spans = vec![ChannelResolvedMentionSpan {
            start: 0,
            end: 5,
            participant: picked.clone(),
        }];
        let outcome = |message: &MessageSummary| {
            let response = read_success(ChannelResponse::Posted {
                channel_id: Some(channel.clone()),
                message: message.clone(),
                wake_count: 1,
                attention: false,
                reply_ack: None,
            });
            post_outcome(response, &channel, post.clone(), &[])
        };
        assert!(matches!(outcome(&message), PostOutcome::Accepted(posted)
            if posted.mention_spans == message.mention_spans));

        // A channel policy can add its Coordinator, after the picked ones and named as such.
        let mut added = message.clone();
        added.mentions.push(other.id.clone());
        assert!(matches!(outcome(&added), PostOutcome::Unknown(_)));
        added.coordinator_addressee = Some(other.clone());
        assert!(matches!(outcome(&added), PostOutcome::Accepted(_)));

        let wrong: [fn(&mut MessageSummary, &Participant); 4] = [
            |message, _| message.mentions.clear(),
            |message, _| message.mention_spans.clear(),
            |message, _| message.mention_spans[0].end = 4,
            |message, other| message.mention_spans[0].participant = other.clone(),
        ];
        for change in wrong {
            let mut changed = message.clone();
            change(&mut changed, &other);
            assert!(matches!(outcome(&changed), PostOutcome::Unknown(_)));
        }
    }

    #[test]
    fn a_picked_binding_counts_only_while_the_roster_still_has_it() {
        let binding = |launch: &str, generation| ChannelMentionBinding {
            participant_id: ParticipantId("agent".into()),
            launch_id: launch.into(),
            binding_generation: generation,
        };
        let roster = [ChannelRosterEntry {
            participant: Participant {
                id: ParticipantId("agent".into()),
                kind: ParticipantKind::Agent,
                display_name: "Mira".into(),
            },
            binding: Some(binding("launch", 2)),
            role: None,
            model: None,
        }];
        assert!(bindings_current(&[binding("launch", 2)], &roster));
        for stale in [binding("launch", 1), binding("relaunched", 2)] {
            assert!(!bindings_current(&[binding("launch", 2), stale], &roster));
        }
        assert!(!bindings_current(&[binding("launch", 2)], &[]));
    }

    #[test]
    fn post_outcome_follows_dispatch_and_receipt_not_cleanup() {
        let timeout = || Err(anyhow::anyhow!("deadline expired"));
        assert!(matches!(
            Progress::BeforeDispatch.finish(timeout()),
            PostOutcome::Rejected(_)
        ));
        assert!(matches!(
            Progress::BeforeDispatch.finish(Err(AuthorityChanged("session changed").into())),
            PostOutcome::AuthorityChanged(_)
        ));
        assert!(matches!(
            Progress::Dispatched.finish(timeout()),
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
            mention_spans: Vec::new(),
            question_form: None,
            question_answer: None,
        };
        assert!(matches!(
            Progress::Resolved(PostOutcome::Accepted(Box::new(accepted)))
                .finish(Err(anyhow::anyhow!("could not detach"))),
            PostOutcome::Accepted(message) if message.sequence == 4
        ));
    }

    #[tokio::test]
    async fn cancelling_post_cleanup_keeps_the_verified_receipt() {
        let (stop, cancelled) = tokio::sync::oneshot::channel();
        let outcome = settle(async { cancelled.await.unwrap() }, async |progress| {
            *progress = Progress::Resolved(PostOutcome::Accepted(Box::new(MessageEntry {
                author: "Author".into(),
                text: "exact text".into(),
                sequence: 4,
                presentation: MessagePresentation::default(),
                attachments: Vec::new(),
                attachment_spans: Vec::new(),
                mention_spans: Vec::new(),
                question_form: None,
                question_answer: None,
            })));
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
                written("plain body", vec![]),
                &[],
            )
        };
        message.mentions.push(coordinator.id.clone());
        assert!(matches!(outcome(message.clone()), PostOutcome::Unknown(_)));
        message.coordinator_addressee = Some(coordinator.clone());
        assert!(
            matches!(outcome(message.clone()), PostOutcome::Accepted(post)
            if post.text == "plain body" && post.sequence == 7
                && post.presentation.recipients == [MessageRecipient {
                    id: coordinator.id.clone(),
                    name_at_commit: Some(coordinator.display_name.clone()),
                    coordinator: true,
                }])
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
    fn an_attachment_keeps_its_posted_identity_but_no_host_path() {
        let posted = descriptor("card.psychoscript");
        let shown = MessageAttachment::from(posted.clone());
        assert_eq!(shown.name, "card.psychoscript");
        assert_eq!(shown.mime_type, "text/plain");
        let (kept, file) = (shown.posted.file.unwrap(), posted.file.unwrap());
        assert_eq!(kept.host_path, std::path::Path::new(""));
        assert_eq!(
            (kept.session_id, kept.sha256, kept.download_only),
            (file.session_id, file.sha256, file.download_only)
        );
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
            written(body, vec![span.clone()]),
            std::slice::from_ref(&attachment),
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
                written(body, vec![]), std::slice::from_ref(&attachment)),
            PostOutcome::Accepted(post) if post.text == body && post.attachment_spans.is_empty()
        ));
        assert!(matches!(
            post_outcome(response.clone(), &channel, written(body, vec![]), &[]),
            PostOutcome::Unknown(_)
        ));
        let other = descriptor("other.txt");
        assert!(matches!(
            post_outcome(response, &channel, written(body, vec![]), &[other]),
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
            written(exact_text, vec![]),
            &[],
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
                    written(exact_text, vec![]),
                    &[]
                ),
                PostOutcome::Unknown(_)
            ));
        }
        let mut contradictory = response(Some(channel.clone()));
        contradictory.ok = false;
        assert!(matches!(
            post_outcome(contradictory, &channel, written(exact_text, vec![]), &[]),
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
                        event: None,
                    },
                    text: "Original text".into(),
                    attachments: Vec::new(),
                    current_delegation: None,
                    author_harness: None,
                    author_model: None,
                    question_form: None,
                    question_answer: None,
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
    fn history_keeps_same_named_agents_role_and_harness_independent() {
        use bkpr_protocol::roles::{RoleAttribution, RoleGrantId, WorkspaceRole};

        let channel = ChannelId("selected".into());
        let mut response = history(channel.as_ref(), &[7, 8], None, None);
        let ChannelResponse::History { messages, .. } = &mut response else {
            unreachable!();
        };
        for (post, id) in messages.iter_mut().zip(["older-agent", "codex-agent"]) {
            post.message.author = Participant {
                id: ParticipantId(id.into()),
                kind: ParticipantKind::Agent,
                display_name: "Coordinator".into(),
            };
        }
        messages[0].message.role = Some(RoleAttribution {
            role: WorkspaceRole::Coordinator,
            grant_id: RoleGrantId("recorded-tenure".into()),
        });
        messages[1].author_harness = Some(HarnessKind::Codex);
        let model = Arc::new(HarnessModel {
            kind: bkpr_protocol::HarnessModelKind::LastUsed,
            id: "provider/native-id".into(),
            provider: Some("provider".into()),
            label: None,
        });
        messages[1].author_model = Some(Arc::clone(&model));

        let page = project_history(response, &channel, HistoryBound::Latest, 2).unwrap();
        let [older, codex] = page.messages.as_slice() else {
            panic!("expected both posts");
        };
        let older_author = older.presentation.author_identity.as_ref().unwrap();
        let codex_author = codex.presentation.author_identity.as_ref().unwrap();
        assert_eq!(older_author.id.as_ref(), "older-agent");
        assert_eq!(codex_author.id.as_ref(), "codex-agent");
        assert!(older.presentation.coordinator);
        assert!(older_author.harness.is_none());
        assert!(!codex.presentation.coordinator);
        assert_eq!(codex_author.harness, Some(HarnessKind::Codex));
        assert!(older_author.model.is_none());
        assert_eq!(codex_author.model.as_deref(), Some(model.as_ref()));
    }

    #[tokio::test]
    async fn roster_keeps_same_named_members_apart_and_refuses_a_stalled_boundary() {
        let channel = ChannelEntry {
            workspace_id: "workspace".into(),
            id: ChannelId(WATCH_CHANNEL.into()),
            name: "#team".into(),
            direct: false,
            can_post: true,
            open_questions: None,
        };
        let member = |id: &str| ChannelRosterEntry {
            participant: Participant {
                id: ParticipantId(id.into()),
                kind: ParticipantKind::Agent,
                display_name: "Mira".into(),
            },
            binding: Some(ChannelMentionBinding {
                participant_id: ParticipantId(id.into()),
                launch_id: format!("launch-{id}"),
                binding_generation: 1,
            }),
            role: None,
            model: None,
        };
        let (first, last) = (member("agent-1"), member("agent-2"));
        let boundary = first.participant.id.clone();
        let page = |entry, next_after| {
            read_success(ChannelResponse::UserRoster {
                participants: vec![entry],
                next_after,
            })
        };
        let start = || {
            (
                roster_page(&channel, None),
                page(first.clone(), Some(boundary.clone())),
            )
        };
        let continuation = || roster_page(&channel, Some(boundary.clone()));
        let roster = channel_script(
            [start(), (continuation(), page(last.clone(), None))],
            async |client| channel_roster(client, &channel, CHANNEL_WATCH_IO_TIMEOUT).await,
        )
        .await
        .unwrap();
        assert_eq!(roster, [first.clone(), last]);
        let result = channel_script(
            [start(), (continuation(), page(first.clone(), None))],
            async |client| channel_roster(client, &channel, CHANNEL_WATCH_IO_TIMEOUT).await,
        )
        .await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("did not advance in ID order")
        );
    }

    #[test]
    fn history_projects_exact_recipients_even_without_body_spans() {
        let channel = ChannelId("selected".into());
        let mut response = history(channel.as_ref(), &[7, 8, 9], None, None);
        let ChannelResponse::History { messages, .. } = &mut response else {
            unreachable!();
        };
        let agent = |id: &str, name: &str| Participant {
            id: ParticipantId(id.into()),
            kind: ParticipantKind::Agent,
            display_name: name.into(),
        };
        let holder = agent("holder", "Sam at commit");
        let teammate = agent("teammate", "Mira at commit");
        let retired = ParticipantId("retired".into());
        for i in [0, 2] {
            messages[i].message.author.kind = ParticipantKind::System;
            messages[i].message.event = Some(Box::new(bkpr_protocol::channels::ChannelEvent {
                kind: "ci.job_failed".into(),
                id: format!("ci.job_failed:{}", i),
                url: None,
            }));
        }
        messages[0].message.mentions = vec![retired.clone(), holder.id.clone()];
        messages[0].message.coordinator_addressee = Some(holder.clone());
        messages[1].message.mentions = vec![teammate.id.clone()];
        messages[1].text = "@Mira check the logs".into();
        messages[1].message.mention_spans =
            vec![bkpr_protocol::channels::ChannelResolvedMentionSpan {
                start: 0,
                end: 5,
                participant: teammate.clone(),
            }];
        messages[2].text = "No committed recipients even if it says @Mira.".into();
        let page = project_history(response, &channel, HistoryBound::Latest, 3).unwrap();
        let addressed = |i: usize| &page.messages[i].presentation.recipients;
        assert_eq!(
            addressed(0),
            &[
                MessageRecipient {
                    id: retired,
                    name_at_commit: None,
                    coordinator: false
                },
                MessageRecipient {
                    id: holder.id,
                    name_at_commit: Some(holder.display_name),
                    coordinator: true,
                },
            ]
        );
        assert_eq!(
            addressed(1),
            &[MessageRecipient {
                id: teammate.id,
                name_at_commit: Some(teammate.display_name),
                coordinator: false,
            },]
        );
        assert!(addressed(2).is_empty());
        assert!(page.messages[2].mention_spans.is_empty());
        let [named] = page.messages[1].mention_spans.as_slice() else {
            panic!("expected the committed mention span");
        };
        assert_eq!((named.start, named.end), (0, 5));
        assert_eq!(named.participant.display_name, "Mira at commit");
    }

    #[tokio::test]
    async fn channel_roster_registration_is_passive_and_ignores_approval_notices() {
        use bkpr_protocol::roles::{RoleEvent, RoleEventKind, RoleRequest, RoleResponse};

        let response = Response {
            version: bkpr_protocol::PROTOCOL_VERSION,
            ok: true,
            result: Some(Payload::Roles(RoleResponse::Activity {})),
            error: None,
            failure: None,
        };
        channel_script(
            [(
                Operation::Roles {
                    request: RoleRequest::Activity { eligible: false },
                },
                response,
            )],
            async |client| role_activity(client, false).await.unwrap(),
        )
        .await;

        let (roster, mut names) = watch::channel(());
        let event = |kind, revision| {
            bkpr_protocol::ClientEvent::roles_changed(RoleEvent { kind, revision })
        };
        assert!(observe_roster_event(&event(RoleEventKind::Approvals, 1), &roster).unwrap());
        assert!(
            !names.has_changed().unwrap(),
            "approval traffic invalidated names"
        );
        for revision in 2..10 {
            assert!(
                observe_roster_event(&event(RoleEventKind::Roster, revision), &roster).unwrap()
            );
        }
        names.changed().await.unwrap();
        assert!(
            !names.has_changed().unwrap(),
            "one roster burst produced multiple pending updates"
        );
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

    #[tokio::test]
    async fn span_support_requires_valid_history_in_the_selected_channel() {
        let channel = ChannelId("selected".into());
        let request = history_operation(&channel, HistoryBound::Latest, SPAN_SUPPORT_PAGE_LIMIT);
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
        for (reply, expected) in [(modern, Some(true)), (legacy, Some(false))]
            .into_iter()
            .chain([
                (history("foreign", &[], None, None), None),
                (history(channel.as_ref(), &[7, 8], None, None), None),
                (history(channel.as_ref(), &[7], None, Some(7)), None),
                (listed(&[], None), None),
            ])
        {
            let support =
                channel_script([(request.clone(), read_success(reply))], async |client| {
                    read_post_span_support(client, &channel, Duration::from_secs(1)).await
                })
                .await;
            assert_eq!(support.ok(), expected);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn span_probe_retries_only_observation_without_making_post_delivery_ambiguous() {
        use bkpr_protocol::RequestAuthorityLoss;

        let channel = ChannelId("selected".into());
        let request = history_operation(&channel, HistoryBound::Latest, SPAN_SUPPORT_PAGE_LIMIT);
        let mut modern = history(channel.as_ref(), &[], None, None);
        let ChannelResponse::History {
            supports_attachment_spans,
            ..
        } = &mut modern
        else {
            unreachable!();
        };
        *supports_attachment_spans = true;
        let probe = async |client: &mut NativeClient<'_>| {
            read_post_span_support(client, &channel, Duration::from_secs(1)).await
        };
        let recovered = channel_script(
            [
                (request.clone(), busy()),
                (request.clone(), read_success(modern)),
            ],
            probe,
        )
        .await;
        assert!(recovered.unwrap());

        let exhausted = channel_script(
            (0..=CHANNEL_BUSY_DELAYS.len()).map(|_| (request.clone(), busy())),
            probe,
        )
        .await;
        assert!(matches!(
            Progress::BeforeDispatch.finish(exhausted.map(|_| ())),
            PostOutcome::Rejected(_)
        ));

        let retired = channel_script(
            [(
                request,
                read_rejection(Some(RequestFailure::AuthorityChanged {
                    reason: RequestAuthorityLoss::AttachmentRetired,
                })),
            )],
            probe,
        )
        .await;
        assert!(matches!(
            Progress::BeforeDispatch.finish(retired.map(|_| ())),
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
                .map(|&(sequence, kind)| ChannelChange {
                    sequence,
                    kind,
                    message_id: None,
                })
                .collect(),
            more,
            status,
        }
    }

    fn form(revision: u64, state: QuestionState) -> Box<QuestionForm> {
        Box::new(QuestionForm {
            questions: vec![Question {
                id: "ship".into(),
                ask: "Ship it?".into(),
                kind: QuestionKind::YesNo,
                options: Vec::new(),
                other: true,
                optional: false,
            }],
            fallback_start: 8,
            state,
            revision,
            author_departed: false,
        })
    }

    fn with_form(sequence: u64, form: Option<Box<QuestionForm>>) -> ChannelMessage {
        let ChannelResponse::History { mut messages, .. } =
            history(WATCH_CHANNEL, &[sequence], None, None)
        else {
            unreachable!();
        };
        let mut message = messages.pop().unwrap();
        message.message.author.kind = ParticipantKind::Agent;
        message.message.intent = PostIntent::Question;
        message.question_form = form;
        message
    }

    fn form_read(sequence: u64) -> Operation {
        message_read(
            &ChannelId(WATCH_CHANNEL.into()),
            &MessageId(format!("message-{sequence}")),
        )
    }

    fn form_reply(sequence: u64, form: Option<Box<QuestionForm>>) -> Response {
        read_success(ChannelResponse::Message {
            message: Box::new(with_form(sequence, form)),
        })
    }

    fn form_changes(
        sequence: u64,
        posts: &[u64],
        forms: &[(u64, u64)],
        status: ChannelSubscriptionStatus,
    ) -> Response {
        let posts: Vec<_> = (posts.iter())
            .map(|&sequence| (sequence, ChannelChangeKind::Post))
            .collect();
        let mut response = changes(WATCH_CHANNEL, sequence, &posts, false, status);
        let ChannelResponse::Changes { changes, .. } = &mut response else {
            unreachable!();
        };
        changes.extend(forms.iter().map(|&(sequence, post)| ChannelChange {
            sequence,
            kind: ChannelChangeKind::Question,
            message_id: Some(MessageId(format!("message-{post}"))),
        }));
        changes.sort_by_key(|change| change.sequence);
        read_success(response)
    }

    #[tokio::test(start_paused = true)]
    async fn a_changed_form_is_read_once_even_when_history_already_passed_its_change() {
        use ChannelSubscriptionStatus::{Active, Closed};
        let dismissed = form(14, QuestionState::Dismissed { at_ms: 1 });
        let received = watch_script([
            (
                history_read(HistoryBound::Latest, MAX_PAGE_LIMIT),
                history_reply(10, &[5], None),
            ),
            (
                subscribe_after(10, MAX_WAIT_MS),
                form_changes(11, &[11], &[], Active),
            ),
            // Another post and two changes of post 2 commit before this read.
            (
                history_read(HistoryBound::After(5), 1),
                history_reply(14, &[6], None),
            ),
            (
                subscribe_after(11, MAX_WAIT_MS),
                form_changes(14, &[12], &[(13, 2), (14, 2)], Active),
            ),
            (form_read(2), form_reply(2, Some(dismissed.clone()))),
            (
                subscribe_after(14, MAX_WAIT_MS),
                form_changes(14, &[], &[], Closed),
            ),
        ])
        .await;
        let [
            ChannelUpdate::Snapshot(_),
            ChannelUpdate::Current,
            ChannelUpdate::Appended(page),
            ChannelUpdate::Form(id, read),
            ChannelUpdate::Closed,
        ] = received.as_slice()
        else {
            panic!("unexpected watch updates: {received:?}");
        };
        assert_eq!(last_post(page), 6);
        assert_eq!((id.as_ref(), read.revision), ("message-2", 14));
        assert_eq!(read.state, dismissed.state);
    }

    #[tokio::test(start_paused = true)]
    async fn forms_kept_from_an_earlier_watch_are_read_before_it_is_current() {
        let answered = form(
            9,
            QuestionState::Withdrawn {
                at_ms: 1,
                reason: None,
            },
        );
        let id = |sequence| MessageId(format!("message-{sequence}"));
        let received = rewatch_script(
            [
                (
                    history_read(HistoryBound::Latest, MAX_PAGE_LIMIT),
                    history_reply(10, &[5], None),
                ),
                (form_read(2), busy()),
                (form_read(2), form_reply(2, Some(answered))),
                // The server was downgraded meanwhile.
                (form_read(3), form_reply(3, None)),
                (
                    subscribe_after(10, 0),
                    form_changes(10, &[], &[], ChannelSubscriptionStatus::Active),
                ),
                (
                    subscribe_after(10, MAX_WAIT_MS),
                    form_changes(10, &[], &[], ChannelSubscriptionStatus::Closed),
                ),
            ],
            vec![id(2), id(3), id(5)],
        )
        .await;
        assert!(
            matches!(
                received.as_slice(),
                [
                    ChannelUpdate::Snapshot(_),
                    ChannelUpdate::Retrying,
                    ChannelUpdate::Form(..),
                    ChannelUpdate::Current,
                    ChannelUpdate::Closed,
                ]
            ),
            "{received:?}"
        );
    }

    #[test]
    fn a_form_change_must_name_its_post() {
        let response = changes(
            "selected",
            11,
            &[(11, ChannelChangeKind::Question)],
            false,
            ChannelSubscriptionStatus::Active,
        );
        assert!(project_changes(response, &ChannelId("selected".into()), 10, 10).is_err());
    }

    fn catalog_cursor(sequence: u64) -> ChannelCatalogCursor {
        ChannelCatalogCursor {
            store_id: "store".into(),
            sequence,
        }
    }

    fn summary(workspace: &str, id: &str, count: u32) -> ChannelSummary {
        let ChannelResponse::Listed { mut channels, .. } = listed(&[(workspace, id)], None) else {
            unreachable!();
        };
        let mut channel = channels.pop().unwrap();
        channel.last_sequence = 9;
        channel.open_questions = (count != 0).then(|| OpenQuestions {
            count,
            oldest: MessageId("message-4".into()),
            oldest_sequence: 4,
            needs_attention: true,
        });
        channel
    }

    fn catalog_read(after: Option<ChannelCatalogPage>) -> Operation {
        Operation::Channels {
            request: ChannelRequest::CatalogSnapshot {
                after,
                limit: MAX_PAGE_LIMIT,
            },
        }
    }

    fn catalog_follow(sequence: u64) -> Operation {
        Operation::Channels {
            request: ChannelRequest::CatalogSubscribe {
                after: catalog_cursor(sequence),
                limit: MAX_PAGE_LIMIT,
                wait_ms: MAX_WAIT_MS,
            },
        }
    }

    fn upserts(sequence: u64, channels: Vec<ChannelSummary>) -> Response {
        read_success(ChannelResponse::CatalogChanges {
            cursor: catalog_cursor(sequence),
            changes: (channels.into_iter())
                .map(|channel| ChannelCatalogChange::Upsert { channel })
                .collect(),
            more: false,
        })
    }

    #[tokio::test(start_paused = true)]
    async fn open_forms_follow_the_catalog_of_their_own_workspace() {
        let next = ChannelCatalogPage {
            cursor: catalog_cursor(5),
            workspace_id: "workspace".into(),
            channel_id: ChannelId("desk".into()),
        };
        let (sender, receiver) = watch::channel(None);
        let mut seen = receiver.clone();
        let steps = [
            (catalog_read(None), busy()),
            (
                catalog_read(None),
                read_success(ChannelResponse::CatalogSnapshot {
                    channels: vec![summary("other", "far", 3), summary("workspace", "desk", 2)],
                    cursor: catalog_cursor(5),
                    next_after: Some(next.clone()),
                }),
            ),
            (
                catalog_read(Some(next)),
                read_success(ChannelResponse::CatalogSnapshot {
                    channels: vec![summary("workspace", "team", 1)],
                    cursor: catalog_cursor(5),
                    next_after: None,
                }),
            ),
            (
                catalog_follow(5),
                upserts(
                    6,
                    vec![summary("workspace", "desk", 0), summary("other", "far", 4)],
                ),
            ),
            (catalog_follow(6), read_rejection(None)),
        ];
        let counts = |channels: &Option<WorkspaceChannels>| {
            let forms = channels.iter().flat_map(|channels| &channels.open_forms);
            let mut counts: Vec<_> = forms.map(|(id, open)| (id.0.clone(), open.count)).collect();
            counts.sort();
            counts
        };
        let first = channel_script(steps, async |client| {
            let follow = observe_channels(client, "workspace", &sender);
            let first = async {
                seen.changed().await.unwrap();
                counts(&seen.borrow_and_update())
            };
            let (ended, first) = tokio::join!(follow, first);
            assert!(ended.is_err(), "a count that can't be followed went stale");
            first
        })
        .await;
        assert_eq!(first, [("desk".into(), 2), ("team".into(), 1)]);
        assert_eq!(counts(&receiver.borrow()), [("team".into(), 1)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_without_a_catalog_doesnt_end_the_watch() {
        let (sender, receiver) = watch::channel(None);
        let waited = channel_script(
            [(catalog_read(None), read_rejection(None))],
            async |client| {
                timeout(
                    Duration::from_secs(1),
                    observe_channels(client, "workspace", &sender),
                )
                .await
            },
        )
        .await;
        assert!(waited.is_err() && receiver.borrow().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn the_catalog_says_when_a_channel_stops_taking_posts() {
        let (sender, receiver) = watch::channel(None);
        let steps = [
            (
                catalog_read(None),
                read_success(ChannelResponse::CatalogSnapshot {
                    channels: vec![
                        summary("other", "far", 0),
                        summary("workspace", WATCH_CHANNEL, 1),
                    ],
                    cursor: catalog_cursor(5),
                    next_after: None,
                }),
            ),
            (
                catalog_follow(5),
                upserts(6, vec![archived(summary("workspace", WATCH_CHANNEL, 1))]),
            ),
            (catalog_follow(6), read_rejection(None)),
        ];
        let mut seen = receiver.clone();
        let posting = |channels: &Option<WorkspaceChannels>| {
            let channels = channels.as_ref().expect("read");
            (
                channels.can_post.len(),
                channels.can_post[&ChannelId(WATCH_CHANNEL.into())],
            )
        };
        let first = channel_script(steps, async |client| {
            let first = async {
                seen.changed().await.unwrap();
                posting(&seen.borrow_and_update())
            };
            tokio::join!(observe_channels(client, "workspace", &sender), first).1
        })
        .await;
        assert_eq!(first, (1, true));
        assert_eq!(posting(&receiver.borrow()), (1, false));
    }

    fn archived(mut channel: ChannelSummary) -> ChannelSummary {
        channel.role_thread = Some(bkpr_protocol::roles::RoleThread {
            role: bkpr_protocol::roles::WorkspaceRole::Coordinator,
            archived: true,
        });
        channel
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_dispatched_to_a_channel_that_became_read_only() {
        let answer = Operation::Channels {
            request: ChannelRequest::ResolveQuestion {
                channel_id: ChannelId(WATCH_CHANNEL.into()),
                message_id: MessageId("message-4".into()),
                idempotency_key: "key".into(),
                action: QuestionAction::Answer {
                    answers: Default::default(),
                },
            },
        };
        for operation in [answer, dismissal()] {
            let registry = serde_json::json!({
                "registry": { "workspaces": [{ "id": "workspace" }] }
            });
            let steps = [
                (
                    Operation::Inspect,
                    Response {
                        result: Some(Payload::Control(registry)),
                        ..read_success(ChannelResponse::CatalogReset {})
                    },
                ),
                (
                    channel_list("workspace", None),
                    read_success(ChannelResponse::Listed {
                        channels: vec![archived(summary("workspace", WATCH_CHANNEL, 1))],
                        next_after: None,
                    }),
                ),
            ];
            let selected = ChannelEntry {
                workspace_id: "workspace".into(),
                id: ChannelId(WATCH_CHANNEL.into()),
                name: "Display".into(),
                direct: false,
                can_post: true,
                open_questions: None,
            };
            let outcome = channel_script(steps, async |client| {
                settle(std::future::pending(), async |progress| {
                    decide(
                        client,
                        &selected,
                        &MessageId("message-4".into()),
                        &operation,
                        Duration::from_secs(1),
                        progress,
                    )
                    .await
                })
                .await
            })
            .await;
            assert!(matches!(outcome, QuestionOutcome::CannotPost(_)));
        }
    }

    async fn resolve(steps: Vec<(Operation, Response)>) -> QuestionOutcome {
        channel_script(steps, async |client| {
            settle(std::future::pending(), async |progress| {
                dispatch_question(
                    client,
                    &ChannelId(WATCH_CHANNEL.into()),
                    &MessageId("message-4".into()),
                    &dismissal(),
                    Duration::from_secs(1),
                    progress,
                )
                .await
            })
            .await
        })
        .await
    }

    fn dismissal() -> Operation {
        Operation::Channels {
            request: ChannelRequest::ResolveQuestion {
                channel_id: ChannelId(WATCH_CHANNEL.into()),
                message_id: MessageId("message-4".into()),
                idempotency_key: "key".into(),
                action: QuestionAction::Dismiss {},
            },
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_decision_is_dispatched_once_and_settled_only_by_its_own_receipt() {
        let open = || {
            (
                form_read(4),
                form_reply(4, Some(form(1, QuestionState::Open))),
            )
        };
        let receipt = |message: &str, accepted| {
            let receipt = bkpr_protocol::channels::QuestionReceipt {
                channel_id: ChannelId(WATCH_CHANNEL.into()),
                message_id: MessageId(message.into()),
                accepted,
                state: QuestionState::Dismissed { at_ms: 7 },
                revision: 12,
                author_departed: true,
                wake_count: 0,
            };
            (
                dismissal(),
                read_success(ChannelResponse::QuestionResolved { receipt }),
            )
        };
        for expected in [true, false] {
            let outcome = resolve(vec![open(), receipt("message-4", expected)]).await;
            let QuestionOutcome::Resolved {
                accepted,
                woken,
                status,
            } = outcome
            else {
                panic!("unexpected outcome {outcome:?}");
            };
            assert_eq!((accepted, woken), (expected, false));
            assert_eq!((status.revision, status.author_departed), (12, true));
        }
        let outcome = resolve(vec![open(), receipt("message-5", true)]).await;
        assert!(matches!(outcome, QuestionOutcome::Unknown(_)));
        let outcome = resolve(vec![open(), (dismissal(), read_rejection(None))]).await;
        assert!(matches!(outcome, QuestionOutcome::Unknown(_)));
        let outcome = resolve(vec![open(), (dismissal(), busy())]).await;
        assert!(matches!(outcome, QuestionOutcome::Rejected(_)));
    }

    #[tokio::test(start_paused = true)]
    async fn an_older_server_is_recognized_before_anything_is_dispatched() {
        let outcome = resolve(vec![(form_read(4), form_reply(4, None))]).await;
        assert!(matches!(outcome, QuestionOutcome::Rejected(reason)
            if reason == QUESTIONS_UNSUPPORTED));
    }

    #[test]
    fn history_keeps_forms_and_answers_with_their_posts() {
        let asked = form(3, QuestionState::Open);
        let answers = QuestionAnswers::from([(
            "ship".into(),
            QuestionAnswer {
                selected: vec![ANSWER_YES.into()],
                ..QuestionAnswer::default()
            },
        )]);
        let mut response = history(WATCH_CHANNEL, &[4, 5], None, None);
        let ChannelResponse::History { messages, .. } = &mut response else {
            unreachable!();
        };
        let answer = Box::new(AnsweredQuestion {
            question: MessageId("message-4".into()),
            question_sequence: 4,
            asker: messages[0].message.author.clone(),
            answers,
        });
        messages[0].question_form = Some(asked.clone());
        messages[1].question_answer = Some(answer.clone());
        let page = project_history(
            response,
            &ChannelId(WATCH_CHANNEL.into()),
            HistoryBound::Latest,
            MAX_PAGE_LIMIT,
        )
        .unwrap();
        assert_eq!(page.messages[0].question_form, Some(asked));
        assert_eq!(page.messages[1].question_answer, Some(answer));
    }

    #[test]
    fn subscriptions_accept_filtered_positions_and_final_posts() {
        use ChannelChangeKind::{Post, Settings};
        use ChannelSubscriptionStatus::{Active, Closed};

        let channel = ChannelId("selected".into());
        let idle = project_changes(
            changes("selected", 12, &[], false, Active),
            &channel,
            10,
            10,
        )
        .unwrap();
        assert_eq!(
            (idle.cursor.sequence, idle.posts, idle.closed),
            (12, 0, false)
        );
        let final_page = project_changes(
            changes("selected", 21, &[(15, Settings), (19, Post)], false, Closed),
            &channel,
            12,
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
            assert!(project_changes(response, &channel, 10, 10).is_err());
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
