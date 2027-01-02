//! Session-local channel requests, durable records and bounded read models.
//!
//! The receiving session supplies the authenticated actor and determines workspace
//! access. Mention bindings identify selected recipients; they confer no authority.

use anyhow::{Result, ensure};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{
    fmt,
    path::{Path, PathBuf},
};

mod questions;
pub(crate) use questions::valid_answers;
pub use questions::*;

/// Maximum records in a list, roster, history or subscription page.
pub const MAX_PAGE_LIMIT: u16 = 64;
/// Maximum summed [`ChannelMessage::content_bytes`] in one history page.
pub const MAX_HISTORY_BYTES: usize = 256 * 1024;
/// Maximum subscription wait in milliseconds; zero performs a nonblocking read.
pub const MAX_WAIT_MS: u32 = 5_000;
/// Maximum participants in an explicit membership set.
pub const MAX_MEMBERS: usize = 256;
/// Maximum resolved mentions in one post.
pub const MAX_MENTIONS: usize = 32;
/// Maximum attachment references in one post.
pub const MAX_ATTACHMENTS: usize = 8;
/// Maximum UTF-8 bytes in a shared-channel post request.
pub const MAX_POST_BYTES: usize = 16 * 1024;
/// Maximum UTF-8 bytes in a retained direct message.
pub const MAX_DIRECT_MESSAGE_BYTES: usize = 64 * 1024;
/// Maximum encoded bytes in one legacy PNG attachment.
pub const MAX_ATTACHMENT_BYTES: usize = 4 * 1024 * 1024;
/// Maximum bytes in one immutable file attachment, inclusive.
pub const MAX_FILE_ATTACHMENT_BYTES: u64 = 1 << 30;
/// Maximum combined bytes of unposted attachments in one session, inclusive.
pub const MAX_UNPOSTED_ATTACHMENT_BYTES: u64 = 4 << 30;
pub(crate) const MAX_FILE_PATH_BYTES: usize = 4096;

/// Reserved empty, owner-read-only file identifying a daemon-managed artifact directory.
pub const MANAGED_ARTIFACT_MARKER: &std::ffi::CStr = c".bkpr-managed-artifacts-v1";

/// Maximum encoded bytes in a static, generated attachment thumbnail.
pub const MAX_THUMBNAIL_BYTES: usize = 128 * 1024;
/// Maximum width and height in pixels of an attachment thumbnail.
pub const MAX_THUMBNAIL_DIMENSION: u32 = 160;
/// Maximum UTF-8 bytes in an opaque identifier or idempotency key.
pub const MAX_ID_BYTES: usize = 256;
/// Maximum UTF-8 bytes in a channel name or participant display label.
pub const MAX_NAME_BYTES: usize = 160;
/// Maximum UTF-8 bytes in a workspace event URL.
pub const MAX_EVENT_URL_BYTES: usize = 2048;
/// Maximum UTF-8 bytes in an attachment description.
pub const MAX_ALT_TEXT_BYTES: usize = 512;

macro_rules! identity {
    ($(#[$doc:meta] $name:ident),+ $(,)?) => {$(
        #[$doc]
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(
            /// Opaque backend-assigned value; not a display name or credential.
            pub String,
        );

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }
    )+};
}

identity! {
    /// Stable channel identity in the owning recoverable session.
    ChannelId,
    /// Immutable identity of one committed message.
    MessageId,
    /// Stable workspace participant identity, distinct from a live launch.
    ParticipantId,
    /// Immutable identity of a session-owned channel attachment.
    AttachmentId,
}

/// Recipient-specific, body-free metadata for one native channel wake batch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelWake {
    /// Exact opaque batch identifier for authenticated lookup.
    pub batch_id: String,
    /// Owning channel of the coalesced posts.
    pub channel_id: ChannelId,
    /// Number of posts represented by this batch for the recipient.
    pub pending_count: u32,
    /// A message directly addressing this recipient, when the batch contains one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub addressed_message_id: Option<MessageId>,
}

/// Which authorized workspace agents are channel members. The session user
/// retains access regardless of membership mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MembershipMode {
    /// Use the explicit participant set.
    Explicit,
    /// Include authorized workspace participants, including future arrivals.
    WorkspaceWide,
}

/// Select policy recipients in addition to the eligible agent author of a reply.
/// The author of the new post is never a wake target.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakePolicy {
    /// Request wakes for all eligible agent members.
    #[default]
    All,
    /// Request wakes for addressed eligible agents. Fall back to all eligible agents
    /// only if no agent was mentioned; a user mention alone does not suppress that fallback.
    AddressedOrAll,
    /// Request wakes only for explicitly addressed eligible agents.
    AddressedOnly,
    /// Add no policy-selected agent wakes; an eligible reply author can still wake.
    None,
    /// Request wakes for explicitly addressed eligible agents.
    /// Without an agent mention, wake the current eligible Coordinator in the
    /// channel, or broadcast within the channel if no Coordinator is available.
    /// An available Coordinator outside an explicit channel's membership does
    /// not receive an implicit wake or cause a broadcast.
    CoordinatorFirst,
}

/// Per-author routing and user attention policy for an ordinary channel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelSettings {
    /// Routing for user-authored posts.
    pub user_wake: WakePolicy,
    /// Routing for agent-authored posts.
    pub agent_wake: WakePolicy,
    /// Whether an agent's question requests user attention.
    pub attention_questions: bool,
    /// Whether an agent's report requests user attention.
    pub attention_reports: bool,
    /// Whether every agent note requests user attention. Notes addressed to the user do so
    /// regardless. Omitted from JSON when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub attention_notes: bool,
    /// Whether every agent post also wakes the current eligible Coordinator in the
    /// channel, whatever `agent_wake` selects. An unavailable Coordinator adds no
    /// wake and never causes a broadcast. Omitted from JSON when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent_wake_coordinator: bool,
}

/// Backend-established participant category.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParticipantKind {
    /// Authenticated session user.
    User,
    /// Authenticated workspace agent participant.
    Agent,
    /// The backend itself, as author of a workspace event. Never a caller, channel
    /// member, mention target or wake recipient.
    System,
}

/// Participant reference and display label, snapshotted when used as a post author.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Participant {
    /// Stable identity used by explicit membership and mentions.
    pub id: ParticipantId,
    /// Authoritative category, not inferred from the display name.
    pub kind: ParticipantKind,
    /// Display label; nonunique and not an authorization selector.
    pub display_name: String,
}

impl Participant {
    /// Validate the stable identity and display label before persisting this participant.
    /// This does not establish the caller's authority to act as the participant.
    pub fn validate(&self) -> Result<()> {
        valid_id(self.id.as_ref())?;
        valid_name(&self.display_name)
    }
}

/// Exact live recipient observed when selecting a structured user mention.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelMentionBinding {
    /// Stable participant being mentioned.
    pub participant_id: ParticipantId,
    /// Exact launch observed for this participant.
    pub launch_id: String,
    /// Nonzero native binding generation observed on that launch.
    pub binding_generation: u64,
}

impl ChannelMentionBinding {
    pub(crate) fn validate(&self) -> Result<()> {
        valid_id(self.participant_id.as_ref())?;
        valid_id(&self.launch_id)?;
        ensure!(
            self.binding_generation != 0,
            "missing channel mention binding generation"
        );
        Ok(())
    }
}

/// Current workspace participant and the binding to retain when selecting an agent mention.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelRosterEntry {
    /// Stable identity and current display label.
    pub participant: Participant,
    /// Exact observed agent binding, never a saved membership reference.
    pub binding: Option<ChannelMentionBinding>,
    /// Current verified role in the roster's workspace, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<crate::roles::RoleAttribution>,
    /// Model observed on this live agent binding, absent when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<std::sync::Arc<crate::HarnessModel>>,
}

impl ChannelRosterEntry {
    pub(crate) fn validate_binding_relationship(&self) -> Result<()> {
        if let Some(binding) = &self.binding {
            ensure!(
                self.participant.kind == ParticipantKind::Agent
                    && binding.participant_id == self.participant.id,
                "channel roster binding does not match its agent participant"
            );
        }
        ensure!(
            self.role.is_none() || self.binding.is_some(),
            "role roster entry requires a live agent binding"
        );
        ensure!(
            self.model.is_none() || self.binding.is_some(),
            "a roster model requires a live agent binding"
        );
        Ok(())
    }
}

/// User-attention intent selected by the author, distinct from wake routing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostIntent {
    /// Ordinary conversation; channel policy or direct address may still notify the user.
    #[default]
    Note,
    /// A question for the user.
    Question,
    /// A result or finding for the user.
    Report,
}

/// Author-supplied pointer to an exact channel message, not a grant to read it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelSource {
    /// Exact owning channel ID; workspace shorthand is not accepted.
    pub channel_id: ChannelId,
    /// Exact message ID within that channel.
    pub message_id: MessageId,
}

/// Display annotation for an explicitly addressed recipient in the original post.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelMentionSpan {
    /// Inclusive UTF-8 byte offset.
    pub start: u32,
    /// Exclusive UTF-8 byte offset.
    pub end: u32,
    /// An exact reference from [`ChannelPost::mentions`], not routing authority.
    pub participant_id: ParticipantId,
}

/// Display annotation with the backend-resolved participant at commit time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelResolvedMentionSpan {
    /// Inclusive UTF-8 byte offset in the original post.
    pub start: u32,
    /// Exclusive UTF-8 byte offset in the original post.
    pub end: u32,
    /// Participant snapshot for rendering only; never used to route a wake.
    pub participant: Participant,
}

/// An inline caption for one committed attachment, never authority to access a file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelAttachmentSpan {
    /// Inclusive UTF-8 byte offset in the original body.
    pub start: u32,
    /// Exclusive UTF-8 byte offset in the original body.
    pub end: u32,
    /// Exact entry in the same post's attachment list.
    pub attachment_id: AttachmentId,
}

impl ChannelAttachmentSpan {
    /// Validate bounded, unique, ordered spans against the body and its authorized file references.
    pub fn validate_all(
        spans: &[Self],
        text: &str,
        attachments: &[AttachmentId],
        mentions: impl Iterator<Item = (u32, u32)> + Clone,
    ) -> Result<()> {
        ensure!(
            attachments.len() <= MAX_ATTACHMENTS,
            "too many attachment references"
        );
        ensure!(
            spans.len() <= MAX_ATTACHMENTS,
            "too many inline attachment spans"
        );
        let mut end = 0;
        for (index, span) in spans.iter().enumerate() {
            ensure!(
                span.start >= end
                    && span.start < span.end
                    && text.get(span.start as usize..span.end as usize).is_some(),
                "invalid inline attachment span"
            );
            let slot = attachments
                .iter()
                .position(|id| id == &span.attachment_id)
                .ok_or_else(|| {
                    anyhow::anyhow!("inline attachment must reference a file in this post")
                })?;
            ensure!(
                !spans[..index]
                    .iter()
                    .any(|other| other.attachment_id == span.attachment_id),
                "duplicate inline attachment"
            );
            let caption = &text[span.start as usize..span.end as usize];
            let number = b'1' + slot as u8;
            ensure!(
                caption
                    .as_bytes()
                    .strip_prefix(b"[Image ")
                    .or_else(|| caption.as_bytes().strip_prefix(b"[File "))
                    == Some(&[number, b']']),
                "inline attachment must annotate its numbered caption"
            );
            ensure!(
                !mentions
                    .clone()
                    .any(|(start, end)| start < span.end && end > span.start),
                "inline attachments cannot overlap mentions"
            );
            end = span.end;
        }
        Ok(())
    }
}

/// A post retry is equivalent only when its authenticated author, channel and every field match.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelPost {
    /// Caller-chosen key; repeat only for an identical request.
    pub idempotency_key: String,
    /// Plain UTF-8 source. Routing never parses mentions from the body.
    pub text: String,
    /// Optional semantic attention signal; ordinary posts use [`PostIntent::Note`].
    #[serde(default)]
    pub intent: PostIntent,
    /// Explicit recipient references resolved by the backend at admission.
    /// User posts use stable participant IDs; agent posts use exact mention handles.
    #[serde(default)]
    pub mentions: Vec<ParticipantId>,
    /// One existing message in the same channel, not a separate thread.
    pub reply_to: Option<MessageId>,
    /// Immutable resources uploaded into the same channel.
    #[serde(default)]
    pub attachments: Vec<AttachmentId>,
    /// Sorted nonoverlapping display annotations for entries in `mentions`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mention_spans: Vec<ChannelMentionSpan>,
    /// Optional positioned captions in the original body, sorted by byte offset.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachment_spans: Vec<ChannelAttachmentSpan>,
    /// Optional context link; posting does not resolve or verify the target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Box<ChannelSource>>,
    /// With `reply_to`, atomically accept responsibility for the agent's already-read delivery.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub acknowledge_reply: bool,
    /// Questions for the user, answered as one form. Requires agent authority and
    /// [`PostIntent::Question`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<Question>,
}

impl ChannelPost {
    /// Validate body, retry key and references without checking channel membership or existence.
    pub fn validate(&self) -> Result<()> {
        valid_id(&self.idempotency_key)?;
        valid_post_text(&self.text)?;
        ensure!(
            !self.text.trim().is_empty()
                || !self.attachments.is_empty()
                || !self.questions.is_empty(),
            "channel post requires text, an attachment or questions"
        );
        if !self.questions.is_empty() {
            ensure!(
                self.intent == PostIntent::Question,
                "a post with questions requires the question intent"
            );
            Question::append_markdown(&self.questions, &self.text)?;
        }
        ensure!(
            !self.acknowledge_reply || self.reply_to.is_some(),
            "acknowledge_reply requires reply_to"
        );
        if let Some(source) = &self.source {
            valid_source_ids(source.channel_id.as_ref(), source.message_id.as_ref())?;
            // Posts stored before this selector existed may still name it, so only
            // new posts are held to it.
            ensure!(
                source.channel_id.as_ref() != "#events",
                "channel source requires an exact channel ID"
            );
        }
        valid_references(&self.mentions, self.reply_to.as_ref(), &self.attachments)?;
        ChannelAttachmentSpan::validate_all(
            &self.attachment_spans,
            &self.text,
            &self.attachments,
            self.mention_spans.iter().map(|span| (span.start, span.end)),
        )?;
        valid_mention_spans(
            self.mention_spans
                .iter()
                .map(|span| (span.start, span.end, &span.participant_id)),
            &self.mentions,
            Some(&self.text),
        )
    }
}

impl fmt::Debug for ChannelPost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChannelPost").finish_non_exhaustive()
    }
}

/// Whether an immutable attachment uses the bounded PNG or bulk file path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttachmentMediaType {
    /// A bounded PNG raster image.
    #[serde(rename = "image/png")]
    Png,
    /// An immutable file whose contents never travel in channel frames.
    #[serde(rename = "file")]
    File,
}

/// PNG bytes for the legacy bounded channel upload.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentUpload {
    /// Only PNG is accepted by this bounded byte path.
    #[serde(
        serialize_with = "attachment_bytes::serialize_png_media",
        deserialize_with = "attachment_bytes::deserialize_png_media"
    )]
    pub media_type: AttachmentMediaType,
    /// Optional display or fallback description.
    pub alt_text: Option<String>,
    /// Encoded raster bytes; diagnostic JSON uses padded standard Base64.
    #[serde(with = "attachment_bytes")]
    pub bytes: Vec<u8>,
}

impl fmt::Debug for AttachmentUpload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttachmentUpload")
            .field("media_type", &self.media_type)
            .field("byte_len", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

/// Immutable attachment metadata. File contents are not included.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AttachmentDescriptor {
    /// Resource reference usable only in its owning channel.
    pub id: AttachmentId,
    /// Whether the resource is a legacy PNG or a bulk file.
    pub media_type: AttachmentMediaType,
    /// Optional display or fallback description.
    pub alt_text: Option<String>,
    /// Exact size of the stored contents in bytes.
    /// File attachments may be empty and are capped at [`MAX_FILE_ATTACHMENT_BYTES`].
    pub byte_len: u32,
    /// Required for bulk files and resolution replies; otherwise legacy PNG may omit it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<AttachmentFile>,
}

impl<'de> Deserialize<'de> for AttachmentDescriptor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename = "AttachmentDescriptor", deny_unknown_fields)]
        struct Fields {
            id: AttachmentId,
            media_type: AttachmentMediaType,
            alt_text: Option<String>,
            byte_len: u32,
            #[serde(default)]
            file: Option<AttachmentFile>,
        }

        let fields = Fields::deserialize(deserializer)?;
        let attachment = Self {
            id: fields.id,
            media_type: fields.media_type,
            alt_text: fields.alt_text,
            byte_len: fields.byte_len,
            file: fields.file,
        };
        attachment.validate().map_err(serde::de::Error::custom)?;
        Ok(attachment)
    }
}

/// Host-local metadata for one immutable session-owned attachment artifact.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentFile {
    /// Durable identity of the owning session endpoint, not its current incarnation.
    pub session_id: String,
    /// Absolute path on the owning host, not a capability or necessarily a local path.
    /// Must be NUL-free and at most 4096 encoded bytes.
    #[serde(with = "crate::path_wire")]
    pub host_path: PathBuf,
    /// Display basename, independent of the storage key.
    pub display_name: String,
    /// Media type without parameters; does not establish that contents are safe to render.
    pub mime_type: String,
    /// Lowercase hexadecimal SHA-256 of the exact stored contents.
    pub sha256: String,
    /// Suppress inline thumbnails. This does not grant or revoke access to the original.
    pub download_only: bool,
}

impl fmt::Debug for AttachmentFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttachmentFile").finish_non_exhaustive()
    }
}

impl AttachmentFile {
    /// Validate bounded artifact metadata and the absolute host path without accessing it.
    pub fn validate(&self) -> Result<()> {
        valid_id(&self.session_id)?;
        valid_file_metadata(&self.display_name, &self.mime_type)?;
        valid_file_sha256(&self.sha256)?;
        valid_file_host_path(&self.host_path)
    }

    fn content_bytes(&self) -> usize {
        self.session_id.len()
            + self.host_path.as_os_str().as_encoded_bytes().len()
            + self.display_name.len()
            + self.mime_type.len()
            + self.sha256.len()
            + size_of::<bool>()
    }
}

/// Caller-supplied file metadata used before the session reserves upload storage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentFileSpec {
    /// UTF-8 display basename, not a storage key.
    pub display_name: String,
    /// Media type without parameters.
    pub mime_type: String,
    /// Exact number of bytes the sender will transfer.
    pub byte_len: u64,
    /// Whether the sender requests no inline thumbnail. This does not govern file access.
    pub download_only: bool,
    /// Optional display or fallback description.
    pub alt_text: Option<String>,
}

impl AttachmentFileSpec {
    /// Validate file metadata, alt text and the inclusive 1 GiB size bound.
    pub fn validate(&self) -> Result<()> {
        valid_file_metadata(&self.display_name, &self.mime_type)?;
        valid_alt_text(self.alt_text.as_deref())?;
        valid_file_attachment_size(self.byte_len)
    }
}

/// Presentation category for a numbered reference, independent of preview permissions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttachmentKind {
    /// An attachment declared as an image.
    Image,
    /// An attachment not declared as an image.
    File,
}

/// Numbered label for a descriptor at its committed position in a post.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AttachmentReference {
    /// Presentation category, not an access or content validation result.
    pub kind: AttachmentKind,
    ordinal: usize,
}

impl fmt::Display for AttachmentReference {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.kind {
            AttachmentKind::Image => "Image",
            AttachmentKind::File => "File",
        };
        write!(formatter, "{kind} {}", self.ordinal)
    }
}

impl AttachmentDescriptor {
    /// Display category derived from committed media metadata, not content or access validation.
    pub fn kind(&self) -> AttachmentKind {
        let image = self.media_type == AttachmentMediaType::Png
            || self.file.as_ref().is_some_and(|file| {
                file.mime_type
                    .split_once('/')
                    .is_some_and(|(family, _)| family.eq_ignore_ascii_case("image"))
            });
        if image {
            AttachmentKind::Image
        } else {
            AttachmentKind::File
        }
    }

    /// Derive a display reference using this descriptor's zero-based slot in the post.
    pub fn reference(&self, slot: usize) -> AttachmentReference {
        AttachmentReference {
            kind: self.kind(),
            ordinal: slot + 1,
        }
    }

    pub(crate) fn validate(&self) -> Result<()> {
        valid_id(self.id.as_ref())?;
        valid_alt_text(self.alt_text.as_deref())?;
        valid_attachment_descriptor_size(self.media_type, self.file.is_some(), self.byte_len)?;
        if let Some(file) = &self.file {
            file.validate()?;
        }
        Ok(())
    }

    fn serialize_png<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        valid_png_attachment(self.media_type)
            .and_then(|()| self.validate())
            .map_err(serde::ser::Error::custom)?;
        self.serialize(serializer)
    }

    fn deserialize_png<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let attachment = Self::deserialize(deserializer)?;
        valid_png_attachment(attachment.media_type).map_err(serde::de::Error::custom)?;
        Ok(attachment)
    }

    pub(crate) fn require_resolved_file(&self) -> Result<()> {
        ensure!(
            self.file.is_some(),
            "resolved attachment is missing file metadata"
        );
        Ok(())
    }

    fn serialize_resolved<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.require_resolved_file()
            .and_then(|()| self.validate())
            .map_err(serde::ser::Error::custom)?;
        self.serialize(serializer)
    }

    fn deserialize_resolved<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let attachment = Self::deserialize(deserializer)?;
        attachment
            .require_resolved_file()
            .map_err(serde::de::Error::custom)?;
        Ok(attachment)
    }

    /// Whether this attachment is declared as an eligible PNG source for a thumbnail.
    /// This is a hint; source contents, size and caller authority are not verified.
    pub fn may_have_thumbnail(&self) -> bool {
        match self.media_type {
            AttachmentMediaType::Png => true,
            AttachmentMediaType::File => self.file.as_ref().is_some_and(|file| {
                !file.download_only && file.mime_type.eq_ignore_ascii_case("image/png")
            }),
        }
    }
}

/// Position in one durable channel's change stream, separate from post sequence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelCursor {
    /// Channel whose change stream issued this cursor.
    pub channel_id: ChannelId,
    /// Last examined position, including any filtered changes; zero is the beginning.
    pub sequence: u64,
}

/// Type of change for a subscriber to reconcile with the typed read operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelChangeKind {
    /// A new message was committed.
    Post,
    /// Channel policy changed.
    Settings,
    /// The explicit membership or membership mode changed.
    Membership,
    /// The authenticated caller's read position advanced.
    ReadPosition,
    /// A form's state changed or the launch that asked ended. Sent only to subscribers
    /// that opted in.
    Question,
}

/// Durable change metadata; contains no message body or notification delivery request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelChange {
    /// Monotonic position in the channel's change stream.
    pub sequence: u64,
    /// Kind of record to refresh.
    pub kind: ChannelChangeKind,
    /// Post to read again, present exactly for [`ChannelChangeKind::Question`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<MessageId>,
}

impl ChannelChange {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(self.sequence > 0, "zero channel change sequence");
        ensure!(
            (self.kind == ChannelChangeKind::Question) == self.message_id.is_some(),
            "only a question change identifies its message"
        );
        valid_optional_id(self.message_id.as_ref())
    }
}

/// Channel discovery metadata and the requesting participant's read position.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelSummary {
    /// Stable identity, independent of the display name.
    pub id: ChannelId,
    /// Owning workspace, independent of its display name.
    pub workspace_id: String,
    /// User-visible channel name.
    pub name: String,
    /// Effective membership mode.
    pub membership: MembershipMode,
    /// Effective wake and attention policy.
    pub settings: ChannelSettings,
    /// Newest committed post sequence, or zero for an empty channel.
    pub last_sequence: u64,
    /// Last post sequence marked read by the authenticated participant, or zero.
    pub read_through: u64,
    /// An unread post qualified for user attention at commit time; false for agents.
    pub unread_attention: bool,
    /// Whether this is a direct channel. Member agents can post by exact channel ID;
    /// users have read-only access.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub direct: bool,
    /// Identifies an active or archived private role thread, never a membership grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_thread: Option<crate::roles::RoleThread>,
    /// Exact unread posts that qualified for user attention at commit time; zero for agents.
    /// Older peers omit this field, so zero can also mean the count is unavailable; use
    /// `unread_attention` when the count is zero.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unread_attention_count: u32,
    /// Forms that the user can still answer or dismiss. Reading the channel doesn't change
    /// them. Absent when there are none, in archived threads and closed workspaces, for
    /// agents and from older peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_questions: Option<OpenQuestions>,
    /// Change-stream position of the latest [`ChannelChangeKind::Question`], or zero. A
    /// reader whose [`ChannelCursor`] is older can find the affected posts with
    /// [`ChannelRequest::Subscribe`]. Zero for agents and from older peers.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub question_change: u64,
}

/// A durable position in one session's user channel catalog.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelCatalogCursor {
    /// Opaque identity of the owning catalog store.
    pub store_id: String,
    /// Last observed revision, including any filtered changes.
    pub sequence: u64,
}

/// Exclusive keyset continuation for a single consistent catalog snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelCatalogPage {
    /// Baseline shared by every page of this snapshot.
    pub cursor: ChannelCatalogCursor,
    /// Last workspace emitted.
    pub workspace_id: String,
    /// Last channel emitted in that workspace.
    pub channel_id: ChannelId,
}

/// A body-free update to the session user's live catalog.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChannelCatalogChange {
    /// Replace or insert the current summary by channel identity.
    Upsert {
        /// Authoritative catalog state, including the user's unread attention.
        channel: ChannelSummary,
    },
    /// Remove the workspace and its channels from the live catalog.
    WorkspaceClosed {
        /// Original workspace identity. Retained history is available separately.
        workspace_id: String,
    },
}

/// Kind of the event recording that a tracked pull request was merged.
pub const EVENT_PULL_REQUEST_MERGED: &str = "pull_request.merged";
/// Kind of the event recording that one CI job or commit status failed.
pub const EVENT_CI_JOB_FAILED: &str = "ci.job_failed";
/// Kind of the event recording that one CI job or commit status succeeded.
pub const EVENT_CI_JOB_PASSED: &str = "ci.job_passed";
/// A managed agent reported that it's blocked, as recorded in [`ChannelEvent::kind`].
pub const EVENT_AGENT_BLOCKED: &str = "agent.blocked";
/// A managed agent reported an error, as recorded in [`ChannelEvent::kind`].
pub const EVENT_AGENT_FAILED: &str = "agent.failed";
/// A usage allowance reached a reported level, as recorded in [`ChannelEvent::kind`].
pub const EVENT_USAGE_THRESHOLD: &str = "usage.threshold";
/// A newer reading confirmed that an allowance reset, as recorded in [`ChannelEvent::kind`].
pub const EVENT_USAGE_RESET: &str = "usage.reset";
/// An allowance's scheduled reset passed without a newer reading, as recorded in
/// [`ChannelEvent::kind`].
pub const EVENT_USAGE_RESET_DUE: &str = "usage.reset_due";
/// Every check of a commit finished, as recorded in [`ChannelEvent::kind`].
pub const EVENT_CI_FINISHED: &str = "ci.finished";
/// A tracked pull request was closed without merging, as recorded in [`ChannelEvent::kind`].
pub const EVENT_PULL_REQUEST_CLOSED: &str = "pull_request.closed";

/// Backend-stamped identity of a workspace event, never accepted from a caller.
///
/// Present only on posts by a [`ParticipantKind::System`] author. A post that merely
/// resembles an event has an ordinary author and no event identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelEvent {
    /// Dotted event kind, such as [`EVENT_PULL_REQUEST_MERGED`]. Readers must tolerate
    /// kinds they don't know; the post body is always readable on its own.
    pub kind: String,
    /// Stable identity of the observed fact, with at most one post per workspace.
    pub id: String,
    /// HTTPS page of the pull request or job, when the provider supplied a safe one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl ChannelEvent {
    pub(crate) fn validate(&self) -> Result<()> {
        valid_id(&self.kind)?;
        valid_id(&self.id)?;
        ensure!(
            self.url.as_ref().is_none_or(|url| {
                url.len() <= MAX_EVENT_URL_BYTES && crate::safe_link(url).is_some()
            }),
            "invalid channel event URL"
        );
        Ok(())
    }
}

/// Ordered message metadata, without the body or attachment bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageSummary {
    /// Immutable message identity.
    pub id: MessageId,
    /// Monotonic post sequence within the channel, starting at one.
    pub sequence: u64,
    /// Backend-established author and display label at commit time.
    pub author: Participant,
    /// Backend commit timestamp in Unix milliseconds.
    pub posted_at_ms: u64,
    /// Semantic attention signal on the post.
    pub intent: PostIntent,
    /// Stable participant IDs addressed at commit, including an implicit Coordinator.
    pub mentions: Vec<ParticipantId>,
    /// Optional reply target in the same channel.
    pub reply_to: Option<MessageId>,
    /// Channel-scoped immutable attachment references.
    pub attachments: Vec<AttachmentId>,
    /// Sorted nonoverlapping presentation spans for resolved entries in `mentions`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mention_spans: Vec<ChannelResolvedMentionSpan>,
    /// Optional author-supplied context link, independent of read access to its target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Box<ChannelSource>>,
    /// Server-stamped historical authorship, independent of current delegation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<crate::roles::RoleAttribution>,
    /// Display snapshot of the Coordinator addressed at commit, implicitly or by role alias.
    /// The agent's ID must also appear in `mentions`; this field grants no authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator_addressee: Option<Participant>,
    /// Backend event recorded by this post, absent on every ordinary post.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<Box<ChannelEvent>>,
}

impl MessageSummary {
    pub(crate) fn validate_mention_spans(&self, text: Option<&str>) -> Result<()> {
        valid_mention_spans(
            self.mention_spans
                .iter()
                .map(|span| (span.start, span.end, &span.participant.id)),
            &self.mentions,
            text,
        )
    }
}

/// One retained post ready to render without fetching its body or attachment metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelMessage {
    /// Committed message metadata.
    pub message: MessageSummary,
    /// Original UTF-8 body.
    pub text: String,
    /// Metadata for the attachment references in `message`, in the same order.
    pub attachments: Vec<AttachmentDescriptor>,
    /// Validated inline captions from the exact authored body.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachment_spans: Vec<ChannelAttachmentSpan>,
    /// Exact historical tenure still current in the viewing workspace at admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_delegation: Option<crate::roles::RoleGrantId>,
    /// Authenticated agent harness at commit time, absent for other authors and older records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_harness: Option<crate::HarnessKind>,
    /// Author's selected or last-used model when admitted, not a claim about generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_model: Option<std::sync::Arc<crate::HarnessModel>>,
    /// Questions this post asks. Sent only to readers that opted in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_form: Option<Box<QuestionForm>>,
    /// Form this post answers. Sent only to readers that opted in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_answer: Option<Box<AnsweredQuestion>>,
}

impl ChannelMessage {
    /// Count body bytes and variable-size metadata, including raw host path bytes,
    /// reference identities and mention offsets. Attachment contents do not count.
    pub fn content_bytes(&self) -> usize {
        let message = &self.message;
        self.text.len()
            + message.id.as_ref().len()
            + message.author.id.as_ref().len()
            + message.author.display_name.len()
            + message
                .mentions
                .iter()
                .map(|id| id.as_ref().len())
                .sum::<usize>()
            + message
                .mention_spans
                .iter()
                .map(|span| {
                    size_of::<u32>() * 2
                        + span.participant.id.as_ref().len()
                        + span.participant.display_name.len()
                })
                .sum::<usize>()
            + message.reply_to.as_ref().map_or(0, |id| id.as_ref().len())
            + message.source.as_ref().map_or(0, |source| {
                source.channel_id.as_ref().len() + source.message_id.as_ref().len()
            })
            + message
                .role
                .as_ref()
                .map_or(0, |role| role.grant_id.0.len())
            + message.coordinator_addressee.as_ref().map_or(0, |holder| {
                holder.id.as_ref().len() + holder.display_name.len()
            })
            + message.event.as_ref().map_or(0, |event| {
                event.kind.len() + event.id.len() + event.url.as_ref().map_or(0, String::len)
            })
            + self.current_delegation.as_ref().map_or(0, |id| id.0.len())
            + usize::from(self.author_harness.is_some())
            + self.author_model.as_ref().map_or(0, |model| {
                1 + model.id.len()
                    + model.provider.as_ref().map_or(0, String::len)
                    + model.label.as_ref().map_or(0, String::len)
            })
            + self
                .question_form
                .as_ref()
                .map_or(0, |form| form.content_bytes())
            + self
                .question_answer
                .as_ref()
                .map_or(0, |answer| answer.content_bytes())
            + self
                .attachment_spans
                .iter()
                .map(|span| size_of::<u32>() * 2 + span.attachment_id.as_ref().len())
                .sum::<usize>()
            + message
                .attachments
                .iter()
                .map(|id| id.as_ref().len())
                .sum::<usize>()
            + self
                .attachments
                .iter()
                .map(|attachment| {
                    attachment.id.as_ref().len()
                        + attachment.alt_text.as_ref().map_or(0, String::len)
                        + attachment
                            .file
                            .as_ref()
                            .map_or(0, AttachmentFile::content_bytes)
                })
                .sum::<usize>()
    }

    pub(crate) fn validate_questions(&self) -> Result<()> {
        let message = &self.message;
        if let Some(form) = &self.question_form {
            ensure!(
                message.author.kind == ParticipantKind::Agent
                    && message.intent == PostIntent::Question,
                "a form requires an agent's question"
            );
            form.validate(&self.text)?;
            ensure!(
                message
                    .mention_spans
                    .iter()
                    .map(|span| span.end)
                    .chain(self.attachment_spans.iter().map(|span| span.end))
                    .all(|end| end <= form.fallback_start),
                "the Markdown version of a form cannot be annotated"
            );
        }
        if let Some(answer) = &self.question_answer {
            ensure!(
                message.author.kind == ParticipantKind::User
                    && message.reply_to.as_ref() == Some(&answer.question),
                "an answer must be the user's reply to its question"
            );
            answer.validate()?;
        }
        Ok(())
    }

    pub(crate) fn validate_attachments(&self) -> Result<()> {
        ensure!(
            self.attachments.len() == self.message.attachments.len()
                && self
                    .attachments
                    .iter()
                    .zip(&self.message.attachments)
                    .all(|(descriptor, id)| descriptor.id == *id),
            "channel attachment descriptors do not match post references"
        );
        ChannelAttachmentSpan::validate_all(
            &self.attachment_spans,
            &self.text,
            &self.message.attachments,
            self.message
                .mention_spans
                .iter()
                .map(|span| (span.start, span.end)),
        )
    }
}

/// Whether a bounded subscription can be resumed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelSubscriptionStatus {
    /// Continue from the returned cursor, including after an idle timeout.
    Active,
    /// No later changes can be obtained through this subscription. Render any
    /// changes included in this final page, but do not poll again.
    Closed,
}

/// Session-local channel operations. The transport supplies the authenticated caller.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChannelRequest {
    /// List accessible channels in one workspace, ordered by opaque identity.
    List {
        /// Exact workspace identity, never a display name.
        workspace_id: String,
        /// Exclude this identity and earlier identities, or begin at the first channel.
        after: Option<ChannelId>,
        /// Maximum number of channels to return.
        limit: u16,
    },
    /// List closed workspaces in this session with retained channels, ordered by opaque
    /// identity. Archived workspaces need not have a recoverable display name. Resume
    /// from the returned continuation, even when a page contains no archives.
    ListArchivedWorkspaces {
        /// Exclusive continuation from the previous page, or absent to start scanning.
        after: Option<String>,
        /// Maximum number of workspace identities to return.
        limit: u16,
    },
    /// List currently authorized members for mention selection, ordered by opaque identity.
    ListMembers {
        /// Channel to inspect.
        channel_id: ChannelId,
        /// Exclude this identity and earlier identities, or begin at the first member.
        after: Option<ParticipantId>,
        /// Maximum number of members to return.
        limit: u16,
    },
    /// List saved explicit member IDs, including inactive members. This is not the
    /// current mention roster; workspace-wide channels return an empty set.
    ListExplicitMembers {
        /// Channel to inspect.
        channel_id: ChannelId,
        /// Exclude this identity and earlier identities, or begin at the first saved member.
        after: Option<ParticipantId>,
        /// Maximum number of saved member IDs to return.
        limit: u16,
    },
    /// Create an ordinary channel in one accessible workspace.
    Create {
        /// Exact workspace identity.
        workspace_id: String,
        /// Display name; no name changes behavior or grants authority.
        name: String,
        /// Explicit or dynamically derived workspace membership.
        membership: MembershipMode,
        /// Initial explicit members; must be empty for workspace-wide membership.
        members: Vec<ParticipantId>,
        /// Initial wake and attention policy.
        settings: ChannelSettings,
    },
    /// Replace policy for future posts without changing already committed notification work.
    SetSettings {
        /// Channel to manage.
        channel_id: ChannelId,
        /// Replacement policy.
        settings: ChannelSettings,
    },
    /// Replace the membership mode and explicit member set.
    SetMembership {
        /// Channel to manage.
        channel_id: ChannelId,
        /// Replacement membership mode.
        membership: MembershipMode,
        /// Replacement explicit set; must be empty for workspace-wide membership.
        members: Vec<ParticipantId>,
    },
    /// Commit a post and its notification work atomically. User agent mentions
    /// require [`Self::PostUser`] instead.
    Post {
        /// Channel to post in.
        channel_id: ChannelId,
        /// Body, retry key and structured references.
        post: ChannelPost,
    },
    /// Read a byte-bounded page of renderable posts without advancing read position.
    /// Supply either `before` or `after`, not both.
    History {
        /// Channel to read.
        channel_id: ChannelId,
        /// Exclude this sequence and newer posts when reading backward.
        before: Option<u64>,
        /// Exclude this sequence and older posts when reading forward; zero starts
        /// at the oldest post. If neither bound is supplied, read from the newest post.
        after: Option<u64>,
        /// Maximum number of posts, which may be reduced by [`MAX_HISTORY_BYTES`].
        limit: u16,
        /// Opt in to bulk file descriptors, which legacy decoders cannot read.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supports_file_attachments: bool,
        /// Request positioned attachment metadata without requiring an upgrade.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supports_attachment_spans: bool,
        /// Opt in to [`ParticipantKind::System`] authors and event identities. Without it,
        /// events stay readable but are projected as agent posts for legacy decoders.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supports_events: bool,
        /// Opt in to structured questions and answers. Without it, only their Markdown
        /// version in the message text is returned.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supports_questions: bool,
    },
    /// Read one message, without moving the caller's read position.
    Read {
        /// Owning channel.
        channel_id: ChannelId,
        /// Exact message to read.
        message_id: MessageId,
        /// Opt in to bulk file descriptors, which legacy decoders cannot read.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supports_file_attachments: bool,
        /// Request positioned attachment metadata without requiring an upgrade.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supports_attachment_spans: bool,
        /// Opt in to [`ParticipantKind::System`] authors and event identities. Without it,
        /// events stay readable but are projected as agent posts for legacy decoders.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supports_events: bool,
        /// Opt in to structured questions and answers. Without it, only their Markdown
        /// version in the message text is returned.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supports_questions: bool,
    },
    /// Advance this participant's read position, independent of notification delivery.
    MarkRead {
        /// Channel the participant attended.
        channel_id: ChannelId,
        /// Newest rendered post sequence, inclusive; never rewinds the read position.
        through: u64,
    },
    /// Read bounded changes after a durable cursor, optionally waiting for new changes.
    Subscribe {
        /// Exact channel whose membership the backend must recheck.
        channel_id: ChannelId,
        /// Resume after this cursor; absence establishes a fresh current baseline.
        after: Option<ChannelCursor>,
        /// Maximum number of changes to return.
        limit: u16,
        /// At most [`MAX_WAIT_MS`], with zero for an immediate read.
        wait_ms: u32,
        /// Opt in to [`ChannelChangeKind::Question`], which legacy decoders cannot read.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supports_questions: bool,
    },
    /// Validate and store one immutable raster attachment.
    /// Unposted uploads expire after 24 hours and share a 64 MiB session-wide budget.
    /// A committed post retains the attachment as part of its history.
    UploadAttachment {
        /// Channel which will own the resource.
        channel_id: ChannelId,
        /// Bytes supplied by the caller, not a path to read on the server.
        upload: AttachmentUpload,
    },
    /// Fetch one raster attachment under the owning channel's current access policy.
    GetAttachment {
        /// Owning channel.
        channel_id: ChannelId,
        /// Exact immutable resource to fetch.
        attachment_id: AttachmentId,
    },
    /// Read one page of the live user catalog, including unselected workspaces.
    CatalogSnapshot {
        /// Omit to start a snapshot, or reuse the previous page's continuation.
        after: Option<ChannelCatalogPage>,
        /// Maximum number of channels in this page.
        limit: u16,
    },
    /// Resume the session user's catalog, optionally waiting for new changes.
    CatalogSubscribe {
        /// Cursor from a complete snapshot or the last applied change page.
        after: ChannelCatalogCursor,
        /// Maximum number of changes in this page.
        limit: u16,
        /// At most [`MAX_WAIT_MS`], or zero for a nonblocking read.
        wait_ms: u32,
    },
    /// Observe current participants in a workspace or shared channel as the session user.
    UserRoster {
        /// Exact owning workspace identity.
        workspace_id: String,
        /// Restrict to members of this shared channel, or list the entire workspace.
        channel_id: Option<ChannelId>,
        /// Exclude this identity and earlier identities, or start at the first.
        after: Option<ParticipantId>,
        /// Maximum number of participants to return.
        limit: u16,
    },
    /// Commit a user post only if every selected agent still has its exact observed binding.
    PostUser {
        /// Shared channel to post in.
        channel_id: ChannelId,
        /// Body, retry key and structured references.
        post: ChannelPost,
        /// One binding per mentioned agent, none for the session user. Part of the retry fingerprint.
        bindings: Vec<ChannelMentionBinding>,
    },
    /// Add one live agent to an ordinary explicit-membership channel as the session user.
    /// If the exact target is already a member, returns the channel without a change.
    InviteUser {
        /// Exact owning channel identity, not shorthand or a display name.
        channel_id: ChannelId,
        /// Agent from the owning workspace's current roster; stale bindings are rejected.
        target: ChannelMentionBinding,
    },
    /// Request admission for a file upload on the current connection.
    BeginFile {
        /// Owning channel.
        channel_id: ChannelId,
        /// Idempotency key for this upload, reusable to query its outcome.
        key: String,
        /// Declared file metadata and exact byte length.
        spec: AttachmentFileSpec,
    },
    /// Look up the outcome of an upload without starting another transfer.
    FileStatus {
        /// Owning channel.
        channel_id: ChannelId,
        /// Idempotency key previously supplied to [`Self::BeginFile`].
        key: String,
    },
    /// Request admission to stream one file under the channel's current access policy.
    ReadFile {
        /// Owning channel.
        channel_id: ChannelId,
        /// Exact immutable file attachment to stream.
        attachment_id: AttachmentId,
    },
    /// Commit a user post with a structured `@coordinator` mention. The exact
    /// selected tenure and holder must still be current and eligible in this channel.
    PostUserWithCoordinator {
        /// Exact owning channel identity.
        channel_id: ChannelId,
        /// Body, retry key and structured references, including the holder's participant ID.
        post: ChannelPost,
        /// Exact bindings for mentioned agents, including the selected holder.
        bindings: Vec<ChannelMentionBinding>,
        /// Tenure selected from the same roster row as the holder's binding.
        /// Part of the retry fingerprint; not a channel access grant.
        coordinator_grant_id: crate::roles::RoleGrantId,
    },
    /// Resolve immutable metadata under the owning channel's current access policy.
    /// May read a legacy PNG to materialize its host-local artifact. Never returns contents.
    ResolveAttachment {
        /// Owning channel.
        channel_id: ChannelId,
        /// Exact immutable resource to resolve.
        attachment_id: AttachmentId,
    },
    /// Request a bounded display raster, never the original attachment.
    GetAttachmentThumbnail {
        /// Exact owning channel.
        channel_id: ChannelId,
        /// Exact immutable resource to preview.
        attachment_id: AttachmentId,
    },
    /// Answer, dismiss or withdraw a form under the caller's authenticated identity.
    /// After an unknown outcome, repeat the identical request or read the message.
    ResolveQuestion {
        /// Exact owning channel.
        channel_id: ChannelId,
        /// Post that asked.
        message_id: MessageId,
        /// Caller-chosen key; repeat only for an identical request.
        idempotency_key: String,
        /// Requested change.
        action: QuestionAction,
    },
}

/// Durable result of acknowledging the parent delivery as part of a reply post.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelReplyAck {
    /// The acknowledged parent, not the new post's message ID.
    pub message_id: MessageId,
    /// Whether this commit newly acknowledged the delivery; false means already acknowledged.
    pub acknowledged: bool,
}

/// Typed channel replies. History and roster projections never carry attachment bytes.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChannelResponse {
    /// Page of channels accessible to the caller.
    Listed {
        /// Channels ordered by identity.
        channels: Vec<ChannelSummary>,
        /// Exclusive continuation when more records are available.
        next_after: Option<ChannelId>,
    },
    /// Page of closed workspaces with retained channels.
    ArchivedWorkspaces {
        /// Exact workspace IDs, ordered by identity. No display names are retained here.
        workspace_ids: Vec<String>,
        /// Last examined workspace ID when more candidates remain, even on an empty page.
        next_after: Option<String>,
    },
    /// Page of current channel participants.
    Members {
        /// Participants ordered by identity.
        participants: Vec<Participant>,
        /// Exclusive continuation when more records are available.
        next_after: Option<ParticipantId>,
    },
    /// Page of saved explicit member IDs, independent of the current roster.
    ExplicitMembers {
        /// Saved member IDs ordered by identity, including members not currently present.
        members: Vec<ParticipantId>,
        /// Exclusive continuation when more saved members are available.
        next_after: Option<ParticipantId>,
    },
    /// Created or updated channel state.
    Channel {
        /// State at the successful mutation.
        channel: ChannelSummary,
    },
    /// Durable acceptance of a post and, if requested, its parent acknowledgment.
    Posted {
        /// Exact owning channel, absent in receipts from older peers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel_id: Option<ChannelId>,
        /// Original committed post metadata, including on an identical retry.
        message: MessageSummary,
        /// Number of frozen wake targets, not the number reached.
        wake_count: u32,
        /// Whether the commit created user-attention work.
        attention: bool,
        /// Explicit acknowledgment receipt, fixed at the original commit on identical retries.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_ack: Option<ChannelReplyAck>,
    },
    /// Bounded retained history and a change-stream baseline from the same snapshot.
    History {
        /// Renderable posts in ascending sequence order, regardless of paging direction.
        messages: Vec<ChannelMessage>,
        /// Exclusive bound for the next older page, when available.
        next_before: Option<u64>,
        /// Exclusive bound for the next newer page, when available.
        next_after: Option<u64>,
        /// Subscribe after this position to reconcile changes since this snapshot.
        cursor: ChannelCursor,
        /// This daemon can commit positioned attachments; sent only to opted-in readers.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supports_attachment_spans: bool,
    },
    /// One retained post ready to render.
    Message {
        /// Original body, committed metadata and lightweight attachment descriptors.
        message: Box<ChannelMessage>,
    },
    /// Confirm the effective read position for the authenticated participant.
    ReadPosition {
        /// Last post sequence marked read, inclusive.
        through: u64,
    },
    /// Subscription page; retention does not depend on subscriber speed.
    Changes {
        /// Position to use when resuming, even if no visible changes were returned.
        cursor: ChannelCursor,
        /// Visible changes in ascending stream order.
        changes: Vec<ChannelChange>,
        /// More changes are immediately available after the cursor.
        more: bool,
        /// Whether to continue polling after consuming this page; a closed page never has `more`.
        status: ChannelSubscriptionStatus,
    },
    /// Durable acceptance of a legacy PNG upload.
    AttachmentUploaded {
        /// Reference and metadata of the stored PNG.
        #[serde(
            serialize_with = "AttachmentDescriptor::serialize_png",
            deserialize_with = "AttachmentDescriptor::deserialize_png"
        )]
        attachment: AttachmentDescriptor,
    },
    /// Fetched immutable legacy PNG.
    #[serde(
        serialize_with = "attachment_bytes::serialize_response",
        deserialize_with = "attachment_bytes::deserialize_response"
    )]
    Attachment {
        /// Metadata of the resource.
        attachment: AttachmentDescriptor,
        /// Encoded raster; native decoding shares the receive allocation, and
        /// diagnostic JSON uses padded standard Base64.
        bytes: bytes::Bytes,
    },
    /// Page of the live catalog at a fixed baseline, ordered by workspace and channel ID.
    CatalogSnapshot {
        /// Catalog entries. A workspace badge is the OR of its entries' unread attention.
        channels: Vec<ChannelSummary>,
        /// Baseline to subscribe from once every page has been applied.
        cursor: ChannelCatalogCursor,
        /// Exclusive continuation when more snapshot entries remain.
        next_after: Option<ChannelCatalogPage>,
    },
    /// Metadata changes only. This page never requests notification delivery.
    CatalogChanges {
        /// Advance to this cursor even if no visible changes were returned.
        cursor: ChannelCatalogCursor,
        /// Changes in stream order; an upsert may already reflect a later commit.
        changes: Vec<ChannelCatalogChange>,
        /// More visible changes are ready without waiting.
        more: bool,
    },
    /// The cursor cannot be continued. Discard partial or cached state and start a snapshot.
    CatalogReset {},
    /// Page of current workspace or channel participants observed by the session user.
    UserRoster {
        /// Participants ordered by stable identity; only agents can have a binding.
        participants: Vec<ChannelRosterEntry>,
        /// Exclusive continuation when more records are available.
        next_after: Option<ParticipantId>,
    },
    /// Resolved metadata for one immutable attachment, with no file contents.
    AttachmentResolved {
        /// Immutable attachment metadata with a host-local file for either media type.
        #[serde(
            serialize_with = "AttachmentDescriptor::serialize_resolved",
            deserialize_with = "AttachmentDescriptor::deserialize_resolved"
        )]
        attachment: AttachmentDescriptor,
    },
    /// A static raster derived from an attachment under current channel read authority.
    AttachmentThumbnail {
        /// Exact resource this preview describes.
        attachment_id: AttachmentId,
        /// A bounded, generated PNG; absent when the source has no usable preview.
        /// Request admission and temporary processing failures return an error instead.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "thumbnail_bytes"
        )]
        bytes: Option<bytes::Bytes>,
    },
    /// Outcome of [`ChannelRequest::ResolveQuestion`].
    QuestionResolved {
        /// Whether the submission was committed, and the form's state.
        receipt: QuestionReceipt,
    },
}

impl fmt::Debug for ChannelResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let variant = match self {
            Self::Listed { .. } => "Listed",
            Self::ArchivedWorkspaces { .. } => "ArchivedWorkspaces",
            Self::Members { .. } => "Members",
            Self::ExplicitMembers { .. } => "ExplicitMembers",
            Self::Channel { .. } => "Channel",
            Self::Posted { .. } => "Posted",
            Self::History { .. } => "History",
            Self::Message { .. } => "Message",
            Self::ReadPosition { .. } => "ReadPosition",
            Self::Changes { .. } => "Changes",
            Self::AttachmentUploaded { .. } => "AttachmentUploaded",
            Self::Attachment { .. } => "Attachment",
            Self::AttachmentThumbnail { .. } => "AttachmentThumbnail",
            Self::CatalogSnapshot { .. } => "CatalogSnapshot",
            Self::CatalogChanges { .. } => "CatalogChanges",
            Self::CatalogReset {} => "CatalogReset",
            Self::UserRoster { .. } => "UserRoster",
            Self::AttachmentResolved { .. } => "AttachmentResolved",
            Self::QuestionResolved { .. } => "QuestionResolved",
        };
        f.debug_struct(variant).finish_non_exhaustive()
    }
}

mod attachment_bytes {
    use super::{
        AttachmentDescriptor, AttachmentMediaType, MAX_ATTACHMENT_BYTES, valid_png_attachment,
        validate_png_attachment_bytes,
    };
    use base64::{Engine, display::Base64Display, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};
    use std::fmt;

    pub(super) fn serialize_png_media<S: Serializer>(
        media: &AttachmentMediaType,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        valid_png_attachment(*media).map_err(ser::Error::custom)?;
        media.serialize(serializer)
    }

    pub(super) fn deserialize_png_media<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<AttachmentMediaType, D::Error> {
        let media = AttachmentMediaType::deserialize(deserializer)?;
        valid_png_attachment(media).map_err(de::Error::custom)?;
        Ok(media)
    }

    pub(super) fn serialize_response<S: Serializer>(
        attachment: &AttachmentDescriptor,
        bytes: &bytes::Bytes,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Fields<'a> {
            attachment: &'a AttachmentDescriptor,
            #[serde(serialize_with = "serialize")]
            bytes: &'a [u8],
        }

        validate_png_attachment_bytes(attachment, bytes.len()).map_err(ser::Error::custom)?;
        attachment.validate().map_err(ser::Error::custom)?;
        Fields { attachment, bytes }.serialize(serializer)
    }

    pub(super) fn deserialize_response<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<(AttachmentDescriptor, bytes::Bytes), D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            attachment: AttachmentDescriptor,
            #[serde(deserialize_with = "deserialize")]
            bytes: bytes::Bytes,
        }

        let Fields { attachment, bytes } = Fields::deserialize(deserializer)?;
        validate_png_attachment_bytes(&attachment, bytes.len()).map_err(de::Error::custom)?;
        Ok((attachment, bytes))
    }

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serialize_bounded::<S, MAX_ATTACHMENT_BYTES>(bytes, serializer)
    }

    pub(super) fn serialize_bounded<S: Serializer, const MAX: usize>(
        bytes: &[u8],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        if !(1..=MAX).contains(&bytes.len()) {
            return Err(ser::Error::custom("channel attachment size outside bounds"));
        }
        serializer.collect_str(&Base64Display::new(bytes, &STANDARD))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>, T: From<Vec<u8>>>(
        deserializer: D,
    ) -> Result<T, D::Error> {
        deserialize_bounded::<D, T, MAX_ATTACHMENT_BYTES>(deserializer)
    }

    pub(super) fn deserialize_bounded<
        'de,
        D: Deserializer<'de>,
        T: From<Vec<u8>>,
        const MAX: usize,
    >(
        deserializer: D,
    ) -> Result<T, D::Error> {
        struct AttachmentBytes<const MAX: usize>;

        impl<const MAX: usize> de::Visitor<'_> for AttachmentBytes<MAX> {
            type Value = Vec<u8>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("bounded padded standard Base64 attachment bytes")
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<Vec<u8>, E> {
                if text.len() > MAX.div_ceil(3) * 4 || !text.len().is_multiple_of(4) {
                    return Err(E::custom("invalid Base64 attachment length"));
                }
                let padding = if text.ends_with("==") {
                    2
                } else {
                    usize::from(text.ends_with('='))
                };
                if !(1..=MAX).contains(&(text.len() / 4 * 3 - padding)) {
                    return Err(E::custom("channel attachment size outside bounds"));
                }
                STANDARD.decode(text).map_err(E::custom)
            }
        }

        deserializer
            .deserialize_str(AttachmentBytes::<MAX>)
            .map(T::from)
    }
}

mod thumbnail_bytes {
    use super::{MAX_THUMBNAIL_BYTES, attachment_bytes};
    use bytes::Bytes;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        bytes: &Option<Bytes>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match bytes {
            Some(bytes) => {
                attachment_bytes::serialize_bounded::<S, MAX_THUMBNAIL_BYTES>(bytes, serializer)
            }
            None => serializer.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Bytes>, D::Error> {
        #[derive(Deserialize)]
        #[serde(transparent)]
        struct Encoded(#[serde(deserialize_with = "deserialize_png")] Bytes);

        fn deserialize_png<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Bytes, D::Error> {
            attachment_bytes::deserialize_bounded::<D, Bytes, MAX_THUMBNAIL_BYTES>(deserializer)
        }

        Option::<Encoded>::deserialize(deserializer).map(|value| value.map(|png| png.0))
    }
}

impl ChannelRequest {
    /// Whether this request only observes channel state and may use a read-only attachment.
    pub fn is_observational(&self) -> bool {
        matches!(
            self,
            Self::List { .. }
                | Self::ListArchivedWorkspaces { .. }
                | Self::ListMembers { .. }
                | Self::ListExplicitMembers { .. }
                | Self::UserRoster { .. }
                | Self::History { .. }
                | Self::Read { .. }
                | Self::Subscribe { .. }
                | Self::GetAttachment { .. }
                | Self::ResolveAttachment { .. }
                | Self::GetAttachmentThumbnail { .. }
                | Self::CatalogSnapshot { .. }
                | Self::CatalogSubscribe { .. }
                | Self::FileStatus { .. }
                | Self::ReadFile { .. }
        )
    }

    /// Validate bounded fields before queueing or dispatch. Access, reference existence,
    /// idempotency, cursor range and raster validity are receiving-service responsibilities.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::List {
                workspace_id,
                after,
                limit,
            } => {
                valid_id(workspace_id)?;
                valid_optional_id(after.as_ref())?;
                valid_limit(*limit)
            }
            Self::ListArchivedWorkspaces { after, limit } => {
                valid_optional_id(after.as_ref())?;
                valid_limit(*limit)
            }
            Self::ListMembers {
                channel_id,
                after,
                limit,
            }
            | Self::ListExplicitMembers {
                channel_id,
                after,
                limit,
            } => {
                valid_id(channel_id.as_ref())?;
                valid_optional_id(after.as_ref())?;
                valid_limit(*limit)
            }
            Self::UserRoster {
                workspace_id,
                channel_id,
                after,
                limit,
            } => {
                valid_id(workspace_id)?;
                valid_optional_id(channel_id.as_ref())?;
                valid_optional_id(after.as_ref())?;
                valid_limit(*limit)
            }
            Self::Create {
                workspace_id,
                name,
                membership,
                members,
                ..
            } => {
                valid_id(workspace_id)?;
                valid_name(name)?;
                valid_members(*membership, members)
            }
            Self::SetSettings { channel_id, .. } | Self::MarkRead { channel_id, .. } => {
                valid_id(channel_id.as_ref())
            }
            Self::SetMembership {
                channel_id,
                membership,
                members,
            } => {
                valid_id(channel_id.as_ref())?;
                valid_members(*membership, members)
            }
            Self::InviteUser { channel_id, target } => {
                valid_id(channel_id.as_ref())?;
                target.validate()
            }
            Self::Post { channel_id, post } => {
                valid_id(channel_id.as_ref())?;
                post.validate()
            }
            Self::PostUser {
                channel_id,
                post,
                bindings,
            }
            | Self::PostUserWithCoordinator {
                channel_id,
                post,
                bindings,
                ..
            } => {
                if let Self::PostUserWithCoordinator {
                    coordinator_grant_id,
                    ..
                } = self
                {
                    valid_id(&coordinator_grant_id.0)?;
                    ensure!(
                        !bindings.is_empty(),
                        "coordinator mention requires an exact holder binding"
                    );
                }
                valid_id(channel_id.as_ref())?;
                post.validate()?;
                ensure!(
                    !post.acknowledge_reply,
                    "acknowledge_reply requires agent authority"
                );
                ensure!(
                    post.questions.is_empty(),
                    "questions require agent authority"
                );
                ensure!(
                    bindings.len() <= post.mentions.len(),
                    "channel mention binding count exceeds mention count"
                );
                for (index, binding) in bindings.iter().enumerate() {
                    binding.validate()?;
                    ensure!(
                        post.mentions.contains(&binding.participant_id),
                        "channel mention binding has no matching mention"
                    );
                    ensure!(
                        !bindings[..index]
                            .iter()
                            .any(|previous| { previous.participant_id == binding.participant_id }),
                        "duplicate channel mention binding"
                    );
                }
                Ok(())
            }
            Self::History {
                channel_id,
                before,
                after,
                limit,
                ..
            } => {
                valid_id(channel_id.as_ref())?;
                ensure!(*before != Some(0), "channel history bound cannot be zero");
                ensure!(
                    before.is_none() || after.is_none(),
                    "channel history cannot use both before and after bounds"
                );
                valid_limit(*limit)
            }
            Self::Read {
                channel_id,
                message_id,
                ..
            } => {
                valid_id(channel_id.as_ref())?;
                valid_id(message_id.as_ref())
            }
            Self::Subscribe {
                channel_id,
                after,
                limit,
                wait_ms,
                ..
            } => {
                valid_id(channel_id.as_ref())?;
                ensure!(
                    after
                        .as_ref()
                        .is_none_or(|cursor| cursor.channel_id == *channel_id),
                    "channel cursor belongs to a different channel"
                );
                ensure!(*wait_ms <= MAX_WAIT_MS, "channel wait exceeds limit");
                valid_limit(*limit)
            }
            Self::UploadAttachment { channel_id, upload } => {
                valid_id(channel_id.as_ref())?;
                valid_png_attachment(upload.media_type)?;
                valid_alt_text(upload.alt_text.as_deref())?;
                valid_attachment_size(upload.bytes.len())
            }
            Self::GetAttachment {
                channel_id,
                attachment_id,
            }
            | Self::ResolveAttachment {
                channel_id,
                attachment_id,
            }
            | Self::GetAttachmentThumbnail {
                channel_id,
                attachment_id,
            } => {
                valid_id(channel_id.as_ref())?;
                valid_id(attachment_id.as_ref())
            }
            Self::ResolveQuestion {
                channel_id,
                message_id,
                idempotency_key,
                action,
            } => {
                valid_id(channel_id.as_ref())?;
                valid_id(message_id.as_ref())?;
                valid_id(idempotency_key)?;
                action.validate()
            }
            Self::CatalogSnapshot { after, limit } => {
                if let Some(page) = after {
                    valid_id(&page.cursor.store_id)?;
                    valid_id(&page.workspace_id)?;
                    valid_id(page.channel_id.as_ref())?;
                }
                valid_limit(*limit)
            }
            Self::CatalogSubscribe {
                after,
                limit,
                wait_ms,
            } => {
                valid_id(&after.store_id)?;
                ensure!(*wait_ms <= MAX_WAIT_MS, "channel wait exceeds limit");
                valid_limit(*limit)
            }
            Self::BeginFile {
                channel_id,
                key,
                spec,
            } => {
                valid_id(channel_id.as_ref())?;
                valid_id(key)?;
                spec.validate()
            }
            Self::FileStatus { channel_id, key } => {
                valid_id(channel_id.as_ref())?;
                valid_id(key)
            }
            Self::ReadFile {
                channel_id,
                attachment_id,
            } => {
                valid_id(channel_id.as_ref())?;
                valid_id(attachment_id.as_ref())
            }
        }
    }
}

fn is_zero<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

fn valid_mention_spans<'a>(
    spans: impl ExactSizeIterator<Item = (u32, u32, &'a ParticipantId)>,
    mentions: &[ParticipantId],
    text: Option<&str>,
) -> Result<()> {
    ensure!(
        spans.len() <= MAX_MENTIONS,
        "channel mention span count exceeds limit"
    );
    let mut previous_end = 0;
    for (start, end, participant_id) in spans {
        ensure!(
            previous_end <= start && start < end && end as usize <= MAX_POST_BYTES,
            "invalid channel mention span interval"
        );
        ensure!(
            text.is_none_or(|text| {
                text.is_char_boundary(start as usize) && text.is_char_boundary(end as usize)
            }),
            "channel mention span is outside the body or splits a UTF-8 character"
        );
        ensure!(
            mentions.contains(participant_id),
            "channel mention span does not reference an addressed participant"
        );
        previous_end = end;
    }
    Ok(())
}

pub(crate) fn valid_id(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty() && value.len() <= MAX_ID_BYTES && !value.chars().any(char::is_control),
        "invalid channel identity or idempotency key"
    );
    Ok(())
}

pub(crate) fn valid_source_ids(channel_id: &str, message_id: &str) -> Result<()> {
    valid_id(channel_id)?;
    ensure!(
        !matches!(channel_id, "#desk" | "#team" | "#coordinator"),
        "channel source requires an exact channel ID"
    );
    valid_id(message_id)
}

pub(crate) fn valid_name(value: &str) -> Result<()> {
    ensure!(
        value.len() <= MAX_NAME_BYTES
            && !value.trim().is_empty()
            && !value.chars().any(char::is_control),
        "invalid channel name or display label"
    );
    Ok(())
}

pub(crate) fn valid_post_text(value: &str) -> Result<()> {
    ensure!(
        value.len() <= MAX_POST_BYTES
            && !value
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\t')),
        "invalid channel post body"
    );
    Ok(())
}

pub(crate) fn valid_alt_text(value: Option<&str>) -> Result<()> {
    ensure!(
        value.is_none_or(
            |text| text.len() <= MAX_ALT_TEXT_BYTES && !text.chars().any(char::is_control)
        ),
        "invalid attachment alt text"
    );
    Ok(())
}

/// Validate a display basename (up to 255 UTF-8 bytes) and a bare ASCII media type.
/// Reject separators, control characters, dot components and MIME parameters.
pub fn valid_file_metadata(display_name: &str, mime_type: &str) -> Result<()> {
    ensure!(
        display_name.len() <= 255
            && !display_name.trim().is_empty()
            && !matches!(display_name, "." | "..")
            && !display_name.contains(['/', '\\'])
            && !display_name.chars().any(char::is_control),
        "invalid attachment display name"
    );
    let valid_token = |token: &str| {
        (1..=127).contains(&token.len())
            && token.as_bytes()[0].is_ascii_alphanumeric()
            && token.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'!' | b'#' | b'$' | b'&' | b'^' | b'_' | b'.' | b'+' | b'-'
                    )
            })
    };
    ensure!(
        mime_type
            .split_once('/')
            .is_some_and(|(kind, subtype)| valid_token(kind) && valid_token(subtype)),
        "invalid attachment MIME type"
    );
    Ok(())
}

pub(crate) fn valid_file_host_path(path: &Path) -> Result<()> {
    let bytes = path.as_os_str().as_encoded_bytes();
    ensure!(
        bytes.len() <= MAX_FILE_PATH_BYTES && path.is_absolute() && !bytes.contains(&0),
        "invalid attachment host path"
    );
    Ok(())
}

pub(crate) fn valid_file_sha256(sha256: &str) -> Result<()> {
    ensure!(
        sha256.len() == 64
            && sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "invalid attachment SHA-256"
    );
    Ok(())
}

fn valid_file_attachment_size(size: u64) -> Result<()> {
    ensure!(
        size <= MAX_FILE_ATTACHMENT_BYTES,
        "channel file attachment size exceeds limit"
    );
    Ok(())
}

pub(crate) fn valid_attachment_descriptor_size(
    media_type: AttachmentMediaType,
    has_file: bool,
    byte_len: u32,
) -> Result<()> {
    match media_type {
        AttachmentMediaType::Png => valid_attachment_size(byte_len as usize),
        AttachmentMediaType::File => {
            ensure!(has_file, "file attachment metadata is missing");
            valid_file_attachment_size(u64::from(byte_len))
        }
    }
}

pub(crate) fn valid_png_attachment(media_type: AttachmentMediaType) -> Result<()> {
    ensure!(
        media_type == AttachmentMediaType::Png,
        "only PNG attachments can use the legacy byte path"
    );
    Ok(())
}

pub(crate) fn validate_png_attachment_bytes(
    attachment: &AttachmentDescriptor,
    len: usize,
) -> Result<()> {
    valid_png_attachment(attachment.media_type)?;
    ensure!(
        attachment.byte_len as usize == len,
        "attachment size mismatch"
    );
    Ok(())
}

pub(crate) fn valid_attachment_size(size: usize) -> Result<()> {
    ensure!(
        (1..=MAX_ATTACHMENT_BYTES).contains(&size),
        "channel attachment size outside bounds"
    );
    Ok(())
}

pub(crate) fn valid_thumbnail_size(size: usize) -> Result<()> {
    ensure!(
        (1..=MAX_THUMBNAIL_BYTES).contains(&size),
        "channel thumbnail size outside bounds"
    );
    Ok(())
}

pub(crate) fn valid_references(
    mentions: &[ParticipantId],
    reply_to: Option<&MessageId>,
    attachments: &[AttachmentId],
) -> Result<()> {
    valid_ids(mentions, MAX_MENTIONS)?;
    valid_optional_id(reply_to)?;
    valid_ids(attachments, MAX_ATTACHMENTS)
}

fn valid_members(mode: MembershipMode, members: &[ParticipantId]) -> Result<()> {
    ensure!(
        mode == MembershipMode::Explicit || members.is_empty(),
        "workspace-wide channel cannot have explicit members"
    );
    valid_ids(members, MAX_MEMBERS)
}

fn valid_ids<T: AsRef<str>>(values: &[T], max: usize) -> Result<()> {
    ensure!(values.len() <= max, "channel reference count exceeds limit");
    let mut seen = std::collections::HashSet::with_capacity(values.len());
    for value in values {
        valid_id(value.as_ref())?;
        ensure!(seen.insert(value.as_ref()), "duplicate channel reference");
    }
    Ok(())
}

fn valid_optional_id(value: Option<&impl AsRef<str>>) -> Result<()> {
    value.map_or(Ok(()), |id| valid_id(id.as_ref()))
}

fn valid_limit(limit: u16) -> Result<()> {
    ensure!(
        (1..=MAX_PAGE_LIMIT).contains(&limit),
        "channel page limit outside bounds"
    );
    Ok(())
}
