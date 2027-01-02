//! Navigation and data state for the Rune client, independent of any widget.
//!
//! The flow: Sessions home → Manage sessions / Settings / SSH host profile, and
//! Sessions → Workspaces → Pane or Chat. The model never performs I/O. Intents queue
//! [`Command`]s for the host, and results return as [`Event`]s tagged with the generation that
//! requested them, so a late result for an abandoned screen never overwrites the current one.

use crate::appearance::{self, GlassPreference, RANGES};
use crate::chat::{Chat, Place};
use crate::consent::{Clipboard, ClipboardAnswer, Notice};
use crate::hosts::{Change, HostEntry};
use crate::identity::{DeviceKey, KeyError};
use crate::notifications::Push;
use crate::terminal::TerminalScreen;
use bkpr_foreground_transport::{
    AttachmentDescriptor, ChannelEntry, ChannelId, ChannelPage, ChannelRosterEntry, ChannelUpdate,
    ClipboardPending, ConsentAccess, CreationOutcome, Endpoint, HistoryBound, HistoryPage,
    HostProfile, MessageId, PaneCatalog, PaneInput, PaneInputOutcome, PaneInputSubmitError,
    PaneScene, PostOutcome, QuestionDecision, QuestionOutcome, QuestionStatus, RoleApproval,
    SessionEntry, SessionInfo, Size, SshAddress, UsageThresholds, UsageView, WorkspaceChannels,
};
use bkpr_mobile_core::chat_draft::{Composer, POST_UNKNOWN, PostRequest};
use bkpr_mobile_core::chat_images::{Cancellation, Key, LoadError, Raster, make_room};
use bkpr_mobile_core::chat_reader::ChatTarget;
use bkpr_mobile_core::chat_widgets::ScriptRequest;
use bkpr_mobile_core::push::{Completion, Job, PushTap, TapJob, Visit as AlertVisit};
use bkpr_mobile_core::usage::{UsageProjection, usage_projection};
use bkpr_protocol::HarnessKind;
use bkpr_widget_client::Support;
use rune::{FileHandle, PhysicalKeyCode, Pixels};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Asynchronous data that is either absent, in flight, available or failed.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Load<T> {
    /// Nothing requested yet.
    #[default]
    Idle,
    /// A request is in flight.
    Loading,
    /// The latest request succeeded.
    Ready(T),
    /// The latest request failed with a user-presentable reason.
    Failed(String),
}

impl<T> Load<T> {
    /// The loaded value, if any.
    pub fn ready(&self) -> Option<&T> {
        match self {
            Self::Ready(value) => Some(value),
            _ => None,
        }
    }
}

/// The presented page. Back walks this hierarchy upwards.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Page {
    /// Attached sessions of connected remotes.
    Home,
    /// Saved remotes, connection and session switches, and the device key.
    Manage,
    /// Adding or editing one SSH host profile.
    Profile,
    /// Notifications and downloads.
    Settings,
    /// Workspaces and panes of one session.
    Workspaces,
    /// One live terminal pane.
    Pane,
    /// A workspace's channels.
    Chat,
}

impl Page {
    /// Back destination unless the page was reached through a shortcut.
    pub(crate) fn parent(self) -> Option<Self> {
        match self {
            Self::Home => None,
            Self::Manage | Self::Settings | Self::Workspaces => Some(Self::Home),
            Self::Profile => Some(Self::Manage),
            Self::Pane | Self::Chat => Some(Self::Workspaces),
        }
    }
}

/// Why a remote operation failed, keeping the distinctions the flow acts on.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FaultKind {
    /// Any other failure; discovery retries these with backoff.
    Other,
    /// The helper refused the session; the remote stays connected.
    Refused,
    /// `bkpr list` completed unsuccessfully; do not reconnect automatically.
    SessionList,
    /// Authority changed; the remote is retired and must be reviewed.
    Authority,
    /// The server offers SSH password authentication for this account.
    Password,
    /// Nothing was sent, because the remote is not connected. Says nothing about a connection.
    Offline,
}

/// A failure with its kind.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Fault {
    /// User-presentable text.
    pub message: String,
    /// What it means for the flow.
    pub kind: FaultKind,
}

impl Fault {
    /// An ordinary failure.
    pub fn other(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: FaultKind::Other,
        }
    }

    /// A command that needed a connected remote.
    pub fn offline() -> Self {
        Self {
            message: "Remote is not connected".into(),
            kind: FaultKind::Offline,
        }
    }
}

/// A host key a server proved during key exchange. Untrusted until the user accepts it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostKey {
    /// Canonical OpenSSH Ed25519 host key line.
    pub pin_line: String,
    /// Its SHA-256 fingerprint for comparison with the host.
    pub fingerprint: String,
}

/// Progress of remote discovery reported by the worker.
#[derive(Clone, Debug)]
pub enum Discovery {
    /// An attempt is running with this status.
    Connecting(String),
    /// Waiting before the next attempt, with this status.
    Retrying(String),
    /// Sessions were listed; the remote is connected.
    Connected(Vec<SessionEntry>),
    /// Discovery stopped without connecting.
    Failed(Fault),
}

/// One channel of an exact session runtime on a remote.
#[derive(Clone, Debug)]
pub struct ChannelRef {
    /// Remote ID.
    pub remote: String,
    /// Exact session runtime.
    pub session: SessionInfo,
    /// The channel.
    pub channel: ChannelEntry,
}

/// A file picked for an upload.
pub enum UploadSource {
    /// The document itself, read through its provider.
    File(FileHandle),
    /// Android's private bounded copy of it, deleted when dropped.
    #[cfg(target_os = "android")]
    Staged(bkpr_android_host::PickedFile),
}

impl UploadSource {
    /// The display name, or empty.
    pub fn name(&self) -> &str {
        match self {
            Self::File(file) => file.name(),
            #[cfg(target_os = "android")]
            Self::Staged(file) => &file.name,
        }
    }

    /// The MIME type its provider reports, if any.
    pub fn mime(&self) -> Option<&str> {
        match self {
            Self::File(file) => file.mime(),
            #[cfg(target_os = "android")]
            Self::Staged(file) => Some(file.mime.as_str()).filter(|mime| !mime.is_empty()),
        }
    }
}

/// Work the host must perform for the model. Commands carry the exact identities to use.
pub enum Command {
    /// Read the device identity and saved remotes.
    LoadSetup,
    /// Create the device identity. Never replaces an existing one.
    CreateKey,
    /// Clear every remote preference, then delete the device identity.
    ForgetKey,
    /// Apply one durable change to the saved remotes.
    Store {
        /// Request generation.
        generation: u64,
        /// The change.
        change: Change,
    },
    /// Observe the host key a server proves, without authenticating.
    Probe {
        /// Remote ID.
        remote: String,
        /// Probe generation.
        generation: u64,
        /// Address to probe.
        address: SshAddress,
    },
    /// Connect a pinned remote and list its sessions, retrying with backoff.
    Connect {
        /// Connection generation.
        generation: u64,
        /// The exact remote, including its pin.
        host: Box<HostEntry>,
        /// Fingerprint of the device key the user saw; a changed key fails closed.
        fingerprint: String,
        /// SSH password for this visit, never stored.
        password: Option<String>,
        /// Install the device key with `password` first, then connect with the key.
        install: bool,
        /// Set when the connection is no longer wanted, connected or not.
        cancel: Cancellation,
    },
    /// Forget one remote's connection and stop its watches.
    Disconnect(String),
    /// List a connected remote's sessions again.
    ListSessions {
        /// Remote ID.
        remote: String,
        /// Request generation.
        generation: u64,
    },
    /// Read one attached session's workspaces for its Home card.
    Summary {
        /// Remote ID.
        remote: String,
        /// Request generation.
        generation: u64,
        /// The session.
        session: SessionEntry,
    },
    /// Read one session's workspaces and panes.
    OpenSession {
        /// Remote ID.
        remote: String,
        /// Request generation.
        generation: u64,
        /// The session.
        session: SessionEntry,
    },
    /// Read the managed harness catalog of the exact host session, not the client installation.
    ListManagedHarnesses {
        /// Remote ID.
        remote: String,
        /// Request generation.
        generation: u64,
        /// Exact session runtime.
        session: SessionInfo,
        /// Withdrawn when the picker or its endpoint is retired.
        cancel: Cancellation,
    },
    /// Launch one chosen harness once in the exact workspace.
    CreateAgent {
        /// Remote ID.
        remote: String,
        /// Request generation.
        generation: u64,
        /// Exact session runtime.
        session: SessionInfo,
        /// Workspace that owns the new pane.
        workspace: String,
        /// Exact harness family requested.
        kind: HarnessKind,
        /// Withdrawn if the endpoint or runtime is retired; not proof that no pane started.
        cancel: Cancellation,
    },
    /// Create a shell in a workspace, or a new workspace with `name`.
    Create {
        /// Remote ID.
        remote: String,
        /// Request generation.
        generation: u64,
        /// Exact session runtime.
        session: SessionInfo,
        /// Existing workspace, or `None` for a new one.
        workspace: Option<String>,
        /// Name of a new workspace.
        name: Option<String>,
    },
    /// Observe provider usage of one session while its overview is shown.
    WatchUsage {
        /// Remote ID.
        remote: String,
        /// Watch generation.
        generation: u64,
        /// Exact session runtime.
        session: SessionInfo,
    },
    /// Stop the usage watch.
    StopUsage,
    /// Attach to one pane, replacing any pane watch.
    WatchPane {
        /// Remote ID.
        remote: String,
        /// Watch generation.
        generation: u64,
        /// Exact session runtime.
        session: SessionInfo,
        /// Exact pane ID.
        pane_id: String,
    },
    /// Submit input to the current pane watch. No outcome is ever replayed.
    PaneInput {
        /// Watch generation.
        generation: u64,
        /// The deliberate input action.
        input: PaneInput,
        /// The line this submits, echoed with its receipt; `None` for any other input.
        submit: Option<Occurrence>,
    },
    /// Report the terminal viewport, or `None` while hidden; `activate` after a deliberate touch.
    Viewport {
        /// Watch generation.
        generation: u64,
        /// Viewport in cells and pixels.
        size: Option<Size>,
        /// Claim size ownership after a touch.
        activate: bool,
    },
    /// Stop the pane watch.
    StopPane,
    /// List one page of a workspace's channels.
    ListChannels {
        /// Remote ID.
        remote: String,
        /// Request generation.
        generation: u64,
        /// Exact session runtime.
        session: SessionInfo,
        /// Workspace ID.
        workspace: String,
        /// Page cursor.
        after: Option<ChannelId>,
    },
    /// Find a channel past the listed catalog pages.
    FindChannel {
        /// Remote ID.
        remote: String,
        /// Request generation.
        generation: u64,
        /// Exact session runtime.
        session: SessionInfo,
        /// Workspace ID.
        workspace: String,
        /// The channel to find.
        channel: ChannelId,
        /// Cursor of the last listed page.
        after: ChannelId,
    },
    /// Observe one channel, replacing any channel watch.
    WatchChannel {
        /// The channel.
        at: ChannelRef,
        /// Watch generation.
        generation: u64,
        /// Posts kept from an earlier watch whose forms may have changed since.
        retained: Vec<MessageId>,
    },
    /// Read one page of channel history.
    History {
        /// The channel.
        at: ChannelRef,
        /// Request generation.
        generation: u64,
        /// Which page.
        bound: HistoryBound,
    },
    /// Read the channel's members, to name unstamped recipients and to pick mentions from.
    ChannelMembers {
        /// Exact selected channel and session.
        at: ChannelRef,
        /// Lookup identity, revoked when the membership snapshot is invalidated.
        request: Occurrence,
        /// Stops the read when its owner retires it.
        cancel: Cancellation,
    },
    /// Stop the channel watch.
    StopChat,
    /// Upload one file into a draft.
    Upload {
        /// The draft's channel.
        at: ChannelRef,
        /// This upload attempt, echoed with its result.
        request: Occurrence,
        /// The picked file.
        file: UploadSource,
        /// Display name.
        name: String,
        /// MIME type.
        mime: String,
        /// Set when the draft no longer wants the file.
        cancel: Cancellation,
    },
    /// Open the platform's document picker, which answers with [`Event::AttachmentPicked`].
    PickAttachment {
        /// This pick, echoed with its answer.
        request: i64,
        /// Set once nothing waits for the answer; ends the picker and any copy it started.
        cancel: Cancellation,
    },
    /// Post once with its own idempotency key.
    Post {
        /// The channel.
        at: ChannelRef,
        /// This post attempt, echoed with its outcome.
        request: Occurrence,
        /// Exact body and uploaded files.
        post: PostRequest,
        /// Set when the chat is left; delivery after dispatch is then unknown.
        cancel: Cancellation,
    },
    /// Answer or dismiss one form.
    ResolveQuestion {
        /// The form's channel.
        at: ChannelRef,
        /// This attempt, echoed with its outcome.
        request: Occurrence,
        /// The post with the form.
        post: MessageId,
        /// What to do with it.
        decision: QuestionDecision,
        /// Idempotency key, which only an identical repetition shares.
        key: String,
        /// Set when the chat is left; the outcome after dispatch is then unknown.
        cancel: Cancellation,
    },
    /// Read one form again after an attempt with an unknown outcome.
    CheckQuestion {
        /// The form's channel.
        at: ChannelRef,
        /// This read, echoed with its result.
        request: Occurrence,
        /// The post with the form.
        post: MessageId,
    },
    /// Read and decode an attachment image: a bounded thumbnail or the original.
    Image {
        /// The channel.
        at: ChannelRef,
        /// Which image.
        key: Key,
        /// Load attempt.
        attempt: u64,
        /// Set when the image is no longer wanted.
        cancel: Cancellation,
    },
    /// Look for the programs that run widgets.
    FindWidgetPrograms,
    /// Read the script of a widget that the reader started.
    Script {
        /// The channel.
        at: ChannelRef,
        /// The start, and the posted file.
        request: ScriptRequest,
    },
    /// Download an attachment.
    Save {
        /// This request, echoed with its result.
        request: Occurrence,
        /// The channel.
        at: ChannelRef,
        /// The attachment.
        key: Key,
        /// Its display name.
        name: String,
        /// The file the user picked, or `None` for the platform's own downloads.
        destination: Option<FileHandle>,
        /// Set when the save is no longer wanted. A file already handed over is still finished
        /// and reported.
        cancel: Cancellation,
    },
    /// Return to the system Downloads folder, or let the user choose another.
    ConfigureDownloads {
        /// Use the system folder.
        system: bool,
    },
    /// Answer one clipboard request of the current pane watch.
    Clipboard {
        /// Watch generation.
        generation: u64,
        /// The exact request shown.
        pending: Arc<ClipboardPending>,
        /// Whether the user allowed it.
        approve: bool,
        /// Revoked as soon as the pane or the foreground is lost.
        access: ConsentAccess,
    },
    /// Run one pairing job, replacing any earlier one.
    Push(Job),
    /// Withdraw the running pairing job.
    StopPush,
    /// Verify the latest explicit notification activation without blocking pairing.
    VerifyAlert {
        /// Exact activation.
        id: Occurrence,
        /// Verification on the saved endpoint.
        job: TapJob,
        /// Withdrawn on supersession, Back or loss of authority.
        cancel: Cancellation,
    },
    /// Report back after the pairing poll interval.
    PollPairing {
        /// Remote ID.
        host: String,
        /// Poll generation.
        generation: u64,
    },
    /// Open the store page of a push distributor.
    OpenDistributorListing,
    /// Use an endpoint a notification job already verified for this remote.
    Adopt {
        /// Remote ID.
        remote: String,
        /// The verified endpoint.
        endpoint: Arc<Endpoint>,
    },
    /// Observe coordinator role approvals of one attached session.
    WatchApprovals {
        /// Remote ID.
        remote: String,
        /// Echoed in the watch's events.
        generation: u64,
        /// The session.
        session: SessionEntry,
    },
    /// Stop one approval watch.
    StopApprovals {
        /// Remote ID.
        remote: String,
        /// Session ID.
        session_id: String,
    },
    /// Answer one displayed role approval.
    Decide {
        /// Remote ID.
        remote: String,
        /// Session ID.
        session_id: String,
        /// The exact approval shown.
        approval: Box<RoleApproval>,
        /// Whether the user assigned the role.
        approve: bool,
        /// Revoked as soon as the remote or the foreground is lost.
        access: ConsentAccess,
    },
    /// Stop every watch and connection, for example when the app goes to the background.
    StopAll,
    /// Replace the stored glass appearance preference.
    SaveAppearance(GlassPreference),
}

impl Command {
    /// A short description naming the command, without payload text.
    pub fn summary(&self) -> String {
        match self {
            Self::LoadSetup => "load setup".into(),
            Self::CreateKey => "create device key".into(),
            Self::ForgetKey => "forget device key".into(),
            Self::Store { change, .. } => format!("store {}", change_summary(change)),
            Self::Probe { address, .. } => format!("probe {address}"),
            Self::Connect { host, .. } => format!("connect {}", host.label()),
            Self::Disconnect(remote) => format!("disconnect {remote}"),
            Self::ListSessions { remote, .. } => format!("list sessions of {remote}"),
            Self::Summary { session, .. } => format!("summarize {}", session.name),
            Self::OpenSession { session, .. } => format!("open session {}", session.name),
            Self::ListManagedHarnesses { .. } => "list managed harnesses".into(),
            Self::CreateAgent {
                workspace, kind, ..
            } => format!("create {} in {workspace}", kind.as_str()),
            Self::Create { workspace, .. } => match workspace {
                Some(workspace) => format!("create shell in {workspace}"),
                None => "create workspace".into(),
            },
            Self::WatchUsage { .. } => "watch usage".into(),
            Self::StopUsage => "stop usage".into(),
            Self::WatchPane { pane_id, .. } => format!("watch pane {pane_id}"),
            Self::PaneInput { input, .. } => match input {
                PaneInput::Enable => "enable input".into(),
                PaneInput::Disable => "disable input".into(),
                PaneInput::Text(_) => "send text".into(),
                PaneInput::Submit(_) => "submit line".into(),
                PaneInput::Key { key, .. } => format!("send key {key}"),
            },
            Self::Viewport { activate: true, .. } => "claim pane size".into(),
            Self::Viewport { .. } => "viewport".into(),
            Self::StopPane => "stop pane".into(),
            Self::ListChannels { workspace, .. } => format!("list channels of {workspace}"),
            Self::FindChannel { channel, .. } => format!("find channel {}", channel.0),
            Self::WatchChannel { at, .. } => format!("watch channel {}", at.channel.id.0),
            Self::History { at, .. } => format!("read history of {}", at.channel.id.0),
            Self::ChannelMembers { at, .. } => format!("read members of {}", at.channel.id.0),
            Self::StopChat => "stop chat".into(),
            Self::Upload { at, .. } => format!("upload to {}", at.channel.id.0),
            Self::PickAttachment { .. } => "pick a document".into(),
            Self::Post { at, post, .. } => format!(
                "post to {} with {} files",
                at.channel.id.0,
                post.attachments.len()
            ),
            Self::ResolveQuestion {
                post,
                decision: QuestionDecision::Dismiss,
                ..
            } => format!("dismiss form {}", post.as_ref()),
            Self::ResolveQuestion { post, .. } => format!("answer form {}", post.as_ref()),
            Self::CheckQuestion { post, .. } => format!("check form {}", post.as_ref()),
            Self::Image { key, .. } if key.full => format!("open image {}", key.attachment),
            Self::Image { key, .. } => format!("preview {}", key.attachment),
            Self::FindWidgetPrograms => "find widget programs".into(),
            Self::Script { request, .. } => format!("read script {}", request.posted.id.as_ref()),
            Self::Save { key, .. } => format!("save {}", key.attachment),
            Self::ConfigureDownloads { system: true } => "use the system downloads".into(),
            Self::ConfigureDownloads { system: false } => "choose a download folder".into(),
            Self::Clipboard {
                pending, approve, ..
            } => format!("answer clipboard request {} {approve}", pending.request_id),
            Self::Push(_) => "notification pairing job".into(),
            Self::StopPush => "stop notification pairing job".into(),
            Self::VerifyAlert { job, .. } => format!("verify alert on {}", job.host()),
            Self::PollPairing { host, .. } => format!("poll pairing of {host}"),
            Self::OpenDistributorListing => "open distributor listing".into(),
            Self::Adopt { remote, .. } => format!("adopt verified endpoint of {remote}"),
            Self::WatchApprovals { session, .. } => format!("watch approvals of {}", session.name),
            Self::StopApprovals { session_id, .. } => format!("stop approvals of {session_id}"),
            Self::Decide {
                approval, approve, ..
            } => format!("decide approval {} {approve}", approval.id.0),
            Self::StopAll => "stop all".into(),
            Self::SaveAppearance(appearance) => format!(
                "save appearance (glass {}, blur {}, tint {}%)",
                appearance.glass, appearance.blur, appearance.tint_percent
            ),
        }
    }
}

fn change_summary(change: &Change) -> String {
    match change {
        Change::Add(_) => "add remote".into(),
        Change::Replace(saved, profile) => {
            format!("replace remote {} with {}", saved.id(), profile.address())
        }
        Change::Remove(_) => "remove remote".into(),
        Change::Trust {
            saved, pin_line, ..
        } => format!("trust remote {} as {pin_line}", saved.id()),
        Change::Enable { .. } => "connect switch".into(),
        Change::Session { .. } => "session switch".into(),
        Change::ClearPreferences => "clear preferences".into(),
    }
}

/// Results reported by the host back to the model.
pub enum Event {
    /// The device identity was read or created.
    Key(Result<Option<DeviceKey>, KeyError>),
    /// Whether this platform can create a device identity.
    KeyCreatable(bool),
    /// Deleting the device identity finished.
    KeyForgotten(Result<(), String>),
    /// Storing the appearance preference finished.
    AppearanceSaved(Result<(), String>),
    /// The saved remotes were read; `writable` says whether remotes can be saved.
    Hosts {
        /// Every remote, fixed ones first.
        hosts: Result<Vec<HostEntry>, String>,
        /// Whether a host store is configured.
        writable: bool,
    },
    /// A durable change finished; on success the ID it created, if any.
    Stored {
        /// Request generation.
        generation: u64,
        /// Outcome.
        result: Result<Option<String>, String>,
    },
    /// A host key probe finished.
    Probed {
        /// Remote ID.
        remote: String,
        /// Probe generation.
        generation: u64,
        /// The canonical pin line and fingerprint.
        result: Result<HostKey, String>,
    },
    /// Discovery progress of one remote.
    Discovery {
        /// Remote ID.
        remote: String,
        /// Connection generation.
        generation: u64,
        /// The progress.
        status: Discovery,
    },
    /// A session refresh finished.
    Sessions {
        /// Remote ID.
        remote: String,
        /// Request generation.
        generation: u64,
        /// The sessions.
        result: Result<Vec<SessionEntry>, Fault>,
    },
    /// A Home card summary finished.
    Summary {
        /// Remote ID.
        remote: String,
        /// Request generation.
        generation: u64,
        /// Session ID.
        session_id: String,
        /// The catalog.
        result: Result<PaneCatalog, Fault>,
    },
    /// A session's catalog was read.
    Catalog {
        /// Request generation.
        generation: u64,
        /// The catalog.
        result: Result<PaneCatalog, Fault>,
    },
    /// A host returned its exact session's managed harness list or a diagnostic.
    ManagedHarnesses {
        /// Request generation.
        generation: u64,
        /// Available harnesses, or a typed fault that may retire the session or remote.
        result: Result<Vec<HarnessKind>, Fault>,
    },
    /// A creation finished.
    Created {
        /// Request generation.
        generation: u64,
        /// What the daemon reported.
        outcome: CreationOutcome,
    },
    /// A usage snapshot, or why the watch stopped.
    Usage {
        /// Watch generation.
        generation: u64,
        /// Snapshot or terminal error.
        result: Result<UsageView, String>,
    },
    /// A decoded scene for a pane watch; acknowledge only after projection.
    Scene(u64, PaneScene),
    /// Whether the pane attachment can take input.
    Running(u64, bool),
    /// The pane watch ended.
    PaneEnded(u64, Result<(), Fault>),
    /// Outcome of an input action, with the line it submitted.
    Input(u64, PaneInputOutcome, Option<Occurrence>),
    /// Input was refused before it reached the attachment, with the line it would have submitted.
    InputRefused(u64, PaneInputSubmitError, Option<Occurrence>),
    /// A channel catalog page was read.
    Channels(u64, Result<ChannelPage, Fault>),
    /// A channel past the listed pages was looked up; `None` when it does not exist.
    ChannelFound(u64, Result<Option<ChannelEntry>, Fault>),
    /// A channel watch update.
    Channel(u64, ChannelUpdate),
    /// The exact channel watch enabled or invalidated its live roster lookup.
    ChannelRoster(u64),
    /// The channel watch ended.
    ChannelEnded(u64, Result<(), Fault>),
    /// A history page was read.
    History(u64, Result<HistoryPage, Fault>),
    /// Names for exactly this lookup, or `None` when the roster was unavailable.
    ChannelMembers(Occurrence, Option<Vec<ChannelRosterEntry>>),
    /// A draft file finished uploading.
    Uploaded {
        /// The draft's channel.
        at: ChannelRef,
        /// The upload attempt that reserved this attachment.
        request: Occurrence,
        /// The stored attachment.
        result: Result<AttachmentDescriptor, Fault>,
    },
    /// Outcome of the post attempt of a remote.
    Posted {
        /// Remote ID.
        remote: String,
        /// The post attempt that submitted the draft.
        request: Occurrence,
        /// Delivery outcome.
        outcome: PostOutcome,
    },
    /// Outcome of an attempt to answer or dismiss a form of a remote.
    QuestionResolved {
        /// Remote ID.
        remote: String,
        /// The attempt.
        request: Occurrence,
        /// What became of it.
        outcome: QuestionOutcome,
    },
    /// State of a form of a remote, read after an attempt with an unknown outcome.
    QuestionChecked {
        /// Remote ID.
        remote: String,
        /// The read.
        request: Occurrence,
        /// The form's state, or `None` if the post has no form.
        result: Result<Option<QuestionStatus>, Fault>,
    },
    /// The forms waiting in every channel of the workspace, or `None` while unknown.
    WorkspaceChannels(u64, Option<WorkspaceChannels>),
    /// An image attempt finished; `None` when the attachment has no thumbnail.
    Image(Key, u64, Result<Option<Raster<Pixels>>, LoadError>),
    /// Whether widgets can run here.
    WidgetPrograms(Support),
    /// The script read for one start of a widget, compared with the posted file.
    Script(u64, Result<String, Fault>),
    /// The download of this request finished.
    Saved(Occurrence, Result<(), Fault>),
    /// The platform's document picker answered; `None` when the user picked nothing.
    AttachmentPicked {
        /// The request the picker was opened with.
        request: i64,
        /// The picked file or a user-presentable failure.
        file: Result<Option<UploadSource>, String>,
    },
    /// Pending role approvals of one session.
    Approvals {
        /// Remote ID.
        remote: String,
        /// Session ID.
        session_id: String,
        /// The watch that reported them.
        generation: u64,
        /// Every pending approval.
        approvals: Vec<RoleApproval>,
    },
    /// The approval watch of one session ended by itself.
    ApprovalsEnded {
        /// Remote ID.
        remote: String,
        /// Session ID.
        session_id: String,
        /// The watch that ended.
        generation: u64,
        /// Why it ended, unless it ended normally.
        error: Option<String>,
    },
    /// A role decision finished.
    Decided(Result<(), String>),
    /// The clipboard request of a pane watch, or `None` once it is withdrawn.
    ClipboardRequested(u64, Option<Arc<ClipboardPending>>),
    /// An answered clipboard request of a pane watch ended.
    ClipboardAnswered(u64, ClipboardAnswer),
    /// The folder downloads go to; empty for the system Downloads.
    DownloadFolder(String),
    /// A pairing job finished, or `None` when it could not be performed.
    Push(Option<Completion>),
    /// The device's push connector changed.
    PushChanged,
    /// The platform admitted an explicit notification activation.
    NotificationTapped(PushTap),
    /// Verification of an exact activation completed.
    AlertVerified(Occurrence, Result<AlertVisit, String>),
    /// A usable hardware keyboard was attached or removed.
    HardwareKeyboard(bool),
    /// The pairing poll interval of a remote passed.
    PairingDue {
        /// Remote ID.
        host: String,
        /// Poll generation.
        generation: u64,
    },
}

/// Connection state of one remote.
#[derive(Clone, Debug, PartialEq)]
pub enum Conn {
    /// Switched off.
    Off,
    /// Reading the host fingerprint before the trust decision.
    Probing,
    /// Discovery attempt in flight.
    Connecting(String),
    /// Waiting to retry.
    Retrying(String),
    /// Sessions listed.
    Connected,
    /// Stopped with this failure.
    Failed(Fault),
}

/// What a Home card shows about its session's workspaces once they were read.
#[derive(Clone, Debug, PartialEq)]
pub enum Summary {
    /// Verified runtime and its workspace summaries.
    Ready {
        /// Connection on which the catalog verified the runtime.
        connection: u64,
        /// Full session identity returned by the catalog read.
        session: SessionInfo,
        /// Workspace IDs, names and pane counts.
        workspaces: Vec<(String, String, usize)>,
    },
    /// Unavailable, with the helper's refusal if any.
    Unavailable(String),
}

/// One saved or fixed remote with its live state.
#[derive(Clone, Debug)]
pub struct Remote {
    /// The saved entry.
    pub host: HostEntry,
    /// Connect switch for the current device key.
    pub enabled: bool,
    /// Sessions attached to Home.
    pub picks: Vec<String>,
    /// Connection state.
    pub conn: Conn,
    /// Last successfully listed sessions, kept while refreshing.
    pub sessions: Option<Vec<SessionEntry>>,
    /// A completed refresh failure. The endpoint stays available for already selected sessions.
    pub(crate) session_refresh_error: Option<String>,
    /// A list refresh is outstanding for this remote's current generation.
    pub(crate) refreshing_sessions: bool,
    /// Home card summaries by session ID.
    pub summaries: BTreeMap<String, Summary>,
    /// Generation of the discovery that admitted this endpoint, not a session list request.
    connection: u64,
    /// Shown sessions whose summary is read again.
    stale: BTreeSet<String>,
    /// Connected with a visit-only password: no file attachments.
    pub password_visit: bool,
    /// The latest connection attempt used a password.
    password_attempt: bool,
    /// Connected only for an alert the user opened while the remote is switched off.
    pub visiting: bool,
    generation: u64,
}

impl Remote {
    /// Count as connected through an endpoint verified elsewhere, dropping any attempt in flight.
    pub(crate) fn adopt(&mut self, generation: u64) {
        self.generation = generation;
        self.conn = Conn::Connected;
        self.password_visit = false;
        self.visiting = !self.enabled;
    }

    fn new(host: HostEntry, credential: Option<&str>, fixed: Option<&Remote>) -> Self {
        let (enabled, picks) = match (credential, fixed) {
            (_, Some(previous))
                if host.saved.is_none() && host.profile == previous.host.profile =>
            {
                (previous.enabled, previous.picks.clone())
            }
            (Some(credential), _) => host.preferences(credential),
            (None, _) => (false, Vec::new()),
        };
        Self {
            host,
            enabled,
            picks,
            conn: Conn::Off,
            sessions: None,
            session_refresh_error: None,
            refreshing_sessions: false,
            summaries: BTreeMap::new(),
            connection: 0,
            stale: BTreeSet::new(),
            password_visit: false,
            password_attempt: false,
            visiting: false,
            generation: 0,
        }
    }

    /// Remote ID.
    pub fn id(&self) -> &str {
        &self.host.id
    }

    /// Whether an authenticated endpoint is available for requests.
    pub fn connected(&self) -> bool {
        self.conn == Conn::Connected
    }

    /// Whether a Home summary can authorize opening Chat on this connection.
    pub(crate) fn home_chat_ready(&self, listed: &SessionEntry, summary: &Summary) -> bool {
        matches!(
            summary,
            Summary::Ready { connection, session, .. }
                if *connection == self.connection
                    && session.session_id == listed.session_id
                    && listed.daemon_id.as_deref() == Some(session.daemon_id.as_str())
        )
    }

    /// Replace the known session list with a verified successful result.
    pub(crate) fn replace_sessions(&mut self, sessions: Vec<SessionEntry>) {
        if let Some(previous) = &self.sessions
            && previous != &sessions
            && (!self.summaries.is_empty() || !self.stale.is_empty())
        {
            let previous: BTreeMap<_, _> = previous
                .iter()
                .filter(|session| session.running)
                .map(|session| (session.session_id.as_str(), &session.daemon_id))
                .collect();
            let unchanged: BTreeSet<_> = sessions
                .iter()
                .filter(|session| {
                    session.running
                        && previous.get(session.session_id.as_str()) == Some(&&session.daemon_id)
                })
                .map(|session| session.session_id.as_str())
                .collect();
            self.summaries
                .retain(|id, _| unchanged.contains(id.as_str()));
            self.stale.retain(|id| unchanged.contains(id.as_str()));
        }
        self.sessions = Some(sessions);
        self.session_refresh_error = None;
        self.refreshing_sessions = false;
    }

    /// Whether the server refused the device key and offers a password instead.
    fn wants_password(&self) -> bool {
        matches!(&self.conn, Conn::Failed(fault) if fault.kind == FaultKind::Password)
    }

    /// The listed name of a session, or empty.
    fn session_name(&self, session_id: &str) -> &str {
        self.sessions
            .iter()
            .flatten()
            .find(|session| session.session_id == session_id)
            .map_or("", |session| session.name.as_str())
    }

    fn mark_summaries_stale(&mut self) {
        self.stale = self
            .shown_sessions()
            .map(|session| session.session_id.clone())
            .collect();
    }

    fn retire_endpoint(&mut self) {
        self.conn = match self.session_refresh_error.take() {
            Some(message) => Conn::Failed(Fault {
                message,
                kind: FaultKind::SessionList,
            }),
            None => Conn::Off,
        };
    }

    /// Attached running sessions, in listing order.
    pub fn shown(&self) -> Vec<&SessionEntry> {
        self.shown_sessions().collect()
    }

    fn shown_sessions(&self) -> impl Iterator<Item = &SessionEntry> {
        self.sessions
            .iter()
            .flatten()
            .filter(|session| session.running && self.picks.contains(&session.session_id))
    }
}

/// The latest approval watch of one session.
struct ApprovalWatch {
    generation: u64,
    /// The daemon it watches; it cannot outlive that one.
    daemon_id: Option<String>,
    /// It ended by itself. The next session list starts another.
    ended: bool,
    /// The error already reported for this session and daemon, until a snapshot succeeds.
    reported_error: Option<String>,
}

const SESSION_GONE: &str = "This session is no longer running.";

const SHOWING_CACHED: &str = "Showing cached workspaces";

const CREATION_UNKNOWN: &str =
    "Creation unconfirmed. Reopen this session to check before trying again.";

const AGENT_TARGET_CHANGED: &str =
    "The session or workspace changed or disconnected. Check Workspaces before trying again.";
const AGENT_PANE_GONE: &str = "The agent started, but its pane is no longer available.";

/// Sessions-in-flight creation state of the workspace overview.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Creation {
    /// Nothing in flight.
    #[default]
    Idle,
    /// A creation is in flight.
    Creating,
    /// The daemon rejected the last creation.
    Failed(String),
    /// Unconfirmed; creation is locked until a fresh catalog arrives.
    Unknown(String),
}

impl Creation {
    /// Why the last creation did not succeed.
    pub fn error(&self) -> Option<&str> {
        match self {
            Self::Failed(error) | Self::Unknown(error) => Some(error),
            Self::Idle | Self::Creating => None,
        }
    }
}

/// One exact account of a usage tile.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct UsageAnchor {
    provider: String,
    account: Option<String>,
    launch: Option<String>,
    local: Option<String>,
}

/// The accounts behind one usage tile of one usage service, whatever its place and labels.
#[derive(PartialEq, Eq)]
pub struct UsageTile {
    instance: Arc<str>,
    anchors: BTreeSet<UsageAnchor>,
}

/// The accounts behind every tile of `view`, in the order [`usage_projection`] lists them.
fn usage_tiles(view: &UsageView) -> Vec<Arc<UsageTile>> {
    let instance: Arc<str> = view.instance_id.as_str().into();
    let anchor = |&index: &u16| {
        let (source, usage) = view.report(view.accounts[usize::from(index)]);
        let key = usage.account.curated_key(source.harness, &source.launch_id);
        UsageAnchor {
            provider: key.provider_id.to_owned(),
            account: key.account_id.map(str::to_owned),
            launch: key.launch_id.map(str::to_owned),
            local: key.local_id.map(str::to_owned),
        }
    };
    view.providers
        .iter()
        .flat_map(|provider| &provider.summary)
        .map(|group| {
            Arc::new(UsageTile {
                instance: instance.clone(),
                anchors: group.accounts.iter().map(anchor).collect(),
            })
        })
        .collect()
}

/// Exactly which quota details are shown: in which visit, and of which accounts.
#[derive(Clone, PartialEq)]
pub struct UsageRef {
    visit: Occurrence,
    tile: Arc<UsageTile>,
}

/// Usage card state.
#[derive(Default)]
pub struct Usage {
    /// Projected rows.
    pub projection: Option<UsageProjection>,
    /// Watch failure.
    pub error: Option<String>,
    /// Whether a snapshot arrived from the current watch.
    pub current: bool,
    /// The tile whose quota details are open.
    pub open: Option<usize>,
    /// Whether the open details list the tile's original observations.
    pub sources: bool,
    /// The accounts behind each tile of the projection.
    tiles: Vec<Arc<UsageTile>>,
    generation: u64,
}

impl Usage {
    /// The one tile now showing exactly the accounts of `shown`.
    fn position(&self, shown: &UsageTile) -> Option<usize> {
        let mut same = (self.tiles.iter().enumerate()).filter(|(_, tile)| ***tile == *shown);
        let (index, _) = same.next()?;
        same.next().is_none().then_some(index)
    }

    /// Show `projection` of `tiles`. Open details follow the one tile of exactly the same accounts,
    /// and close without one.
    fn replace(&mut self, projection: UsageProjection, tiles: Vec<Arc<UsageTile>>) {
        let shown = self.open.and_then(|open| self.tiles.get(open).cloned());
        self.tiles = tiles;
        self.open = shown.and_then(|shown| self.position(&shown));
        self.projection = Some(projection);
    }
}

fn same_runtime(a: &SessionInfo, b: &SessionInfo) -> bool {
    a.session_id == b.session_id
        && a.daemon_id == b.daemon_id
        && a.session_instance_id == b.session_instance_id
}

struct CreationRequest {
    generation: u64,
    agent: Option<AgentLaunch>,
}

struct AgentLaunch {
    form: Occurrence,
    cancel: Cancellation,
}

impl Drop for AgentLaunch {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// One opened session: its overview, disclosure and usage.
pub struct Visit {
    /// Remote ID.
    pub remote: String,
    /// The listed session.
    pub session: SessionEntry,
    /// The latest catalog, kept while refreshing.
    pub catalog: Option<PaneCatalog>,
    /// A refresh is in flight.
    pub refreshing: bool,
    /// Expanded workspace IDs.
    pub expanded: BTreeSet<String>,
    /// Status line, such as "Refreshing workspaces…".
    pub status: Option<String>,
    /// Shell, workspace or managed agent creation.
    pub creation: Creation,
    /// The creation whose receipt is awaited, whatever is read meanwhile.
    creation_request: Option<CreationRequest>,
    /// Provider usage.
    pub usage: Usage,
    /// This visit, from opening the session until opening it again.
    pub occurrence: Occurrence,
    /// How far its overview is scrolled, in points.
    pub scroll: f32,
    generation: u64,
    verified: bool,
}

impl Visit {
    /// A visit whose workspaces are not read yet.
    pub(crate) fn new(remote: &str, session: SessionEntry) -> Self {
        Self {
            remote: remote.to_owned(),
            session,
            catalog: None,
            refreshing: false,
            expanded: BTreeSet::new(),
            status: None,
            creation: Creation::Idle,
            creation_request: None,
            usage: Usage::default(),
            occurrence: Occurrence::fresh(),
            scroll: 0.0,
            generation: 0,
            verified: false,
        }
    }

    /// Show `catalog`, without the usage of another session runtime. Returns whether usage has to
    /// be watched anew: a watch opens its session by name, so a renamed one needs that too.
    pub(crate) fn show_catalog(&mut self, catalog: PaneCatalog) -> bool {
        let session = &catalog.session;
        let same_runtime = self
            .info()
            .is_some_and(|shown| same_runtime(shown, session));
        self.supersede_read(None);
        self.verified = true;
        if same_runtime
            && self
                .catalog
                .as_ref()
                .is_some_and(|shown| shown.revision > catalog.revision)
        {
            return false;
        }
        let watch = self.info() != Some(session);
        if !same_runtime {
            self.retire_agent_launch();
            if self.catalog.is_some() {
                self.occurrence = Occurrence::fresh();
            }
            self.usage = Usage::default();
        }
        self.expanded.retain(|id| {
            catalog
                .workspaces
                .iter()
                .any(|workspace| workspace.workspace_id == *id)
        });
        self.catalog = Some(catalog);
        watch
    }

    /// Ignore the catalog read in flight, whatever comes of it, and show `status` instead of its
    /// progress.
    fn supersede_read(&mut self, status: Option<&str>) {
        self.generation = 0;
        if std::mem::take(&mut self.refreshing) {
            self.status = status.map(str::to_owned);
        }
    }

    /// Keep the usage shown, as an older observation.
    fn retire_usage(&mut self) {
        self.usage.generation = 0;
        self.usage.current = false;
    }

    fn invalidate(&mut self) {
        self.supersede_read(None);
        self.retire_usage();
        self.retire_agent_launch();
        self.verified = false;
    }

    fn retire_agent_launch(&self) {
        if let Some(agent) = self
            .creation_request
            .as_ref()
            .and_then(|request| request.agent.as_ref())
        {
            agent.cancel.cancel();
        }
    }

    /// Which quota details are open.
    pub fn shown_usage(&self) -> Option<UsageRef> {
        Some(UsageRef {
            visit: self.occurrence,
            tile: self.usage.tiles.get(self.usage.open?)?.clone(),
        })
    }

    /// Whether `shown` belongs to this visit.
    pub fn owns_usage(&self, shown: &UsageRef) -> bool {
        shown.visit == self.occurrence
    }

    /// Whether the open quota details are `shown`.
    pub fn shows_usage(&self, shown: &UsageRef) -> bool {
        self.owns_usage(shown)
            && (self.usage.open)
                .and_then(|open| self.usage.tiles.get(open))
                .is_some_and(|tile| *tile == shown.tile)
    }

    /// The tile now showing exactly the accounts of `shown`, if a single one does.
    pub fn usage_position(&self, shown: &UsageRef) -> Option<usize> {
        self.owns_usage(shown)
            .then(|| self.usage.position(&shown.tile))
            .flatten()
    }

    /// The exact session runtime, once read.
    pub fn info(&self) -> Option<&SessionInfo> {
        self.catalog.as_ref().map(|catalog| &catalog.session)
    }
}

/// Keyboard authority of the presented pane.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputState {
    /// No grant.
    Off,
    /// Enable sent.
    Enabling,
    /// Grant confirmed.
    Enabled,
    /// Input was refused because too much was waiting. Nothing more is sent until the user has
    /// checked the line: see [`Model::continue_input`].
    Refused(Occurrence),
    /// An ambiguous or refused outcome blocks this attachment; nothing is replayed.
    Blocked,
}

const QUEUED_INPUT_UNKNOWN: &str = "Some queued input was not confirmed. Nothing was retried.";
const INPUT_UNKNOWN: &str = "Input delivery is unknown. Nothing was retried.";
const ENTER_UNKNOWN: &str = "Text was queued, but Enter delivery is unknown. Nothing was retried.";
const SUBMIT_PENDING: &str = "A terminal submission is still pending.";
const INPUT_NOT_READY: &str = "Input is not ready. This input was not sent.";
const INPUT_FULL: &str = "Some input was not sent. Check the line before you continue.";

/// What became of one submitted line. Nothing is sent again whatever the answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitFate {
    /// The daemon queued the line and its Enter.
    Accepted,
    /// Nothing was queued.
    NotSent,
    /// The text was queued, but its Enter was not.
    TextOnly,
    /// The text was queued; whether its Enter was is unknown.
    EnterUnknown,
    /// Whether anything was queued is unknown.
    Unknown,
}

impl From<PaneInputOutcome> for SubmitFate {
    fn from(outcome: PaneInputOutcome) -> Self {
        match outcome {
            PaneInputOutcome::Accepted => Self::Accepted,
            PaneInputOutcome::TextOnly { .. } => Self::TextOnly,
            PaneInputOutcome::EnterUnknown => Self::EnterUnknown,
            PaneInputOutcome::NoBytes | PaneInputOutcome::Rejected | PaneInputOutcome::Canceled => {
                Self::NotSent
            }
            PaneInputOutcome::Unknown | PaneInputOutcome::Enabled | PaneInputOutcome::Disabled => {
                Self::Unknown
            }
        }
    }
}

/// The presented terminal pane.
pub struct PaneView {
    /// Remote ID.
    pub remote: String,
    /// Watch generation.
    pub generation: u64,
    /// Exact session runtime.
    pub session: SessionInfo,
    /// Exact pane ID.
    pub pane_id: String,
    /// Breadcrumb: session name.
    pub session_name: String,
    /// Breadcrumb: workspace name.
    pub workspace_name: String,
    /// Pane title.
    pub title: String,
    /// Projected canonical scene.
    pub terminal: TerminalScreen,
    /// Whether the attachment is live.
    pub running: bool,
    /// Paused by backgrounding; "Resume watching" re-attaches.
    pub paused: bool,
    /// Paused with nothing left unconfirmed, so it re-attaches by itself once reconnected.
    resumes: bool,
    /// Keyboard authority.
    pub input: InputState,
    /// Progress of the attachment itself, such as "Opening pane…".
    status: Option<String>,
    /// What became of input that was not plainly accepted; later accepted keys do not clear it.
    notice: Option<&'static str>,
    /// Whether input was refused: a key held since before that must be pressed again.
    stale_holds: bool,
    /// The last key pressed while input was granted, since a refusal.
    pressed: Option<PhysicalKeyCode>,
    /// Unconfirmed writes.
    pub pending: usize,
    /// The submitted line that is unconfirmed.
    pub submitting: Option<Occurrence>,
    /// Last viewport sent.
    pub viewport: Option<Size>,
}

impl PaneView {
    /// What the user must know about its input when the attachment ends.
    fn retirement_notice(&self) -> Option<&'static str> {
        if self.pending > 0 && !self.delivery_unknown() {
            return Some(QUEUED_INPUT_UNKNOWN);
        }
        self.notice
    }

    /// `message` about the ended attachment, followed by its input notice.
    fn explain(&self, message: impl Into<String>) -> String {
        let message = message.into();
        match self.retirement_notice() {
            Some(notice) => format!("{message}\n{notice}"),
            None => message,
        }
    }

    /// The line to show about this pane: what became of its input, else its progress. A paused
    /// pane's status has both.
    pub fn message(&self) -> Option<&str> {
        let status = self.status.as_deref();
        if self.paused {
            status
        } else {
            self.notice.or(status)
        }
    }

    fn delivery_unknown(&self) -> bool {
        matches!(
            self.notice,
            Some(QUEUED_INPUT_UNKNOWN | INPUT_UNKNOWN | ENTER_UNKNOWN)
        )
    }

    /// Replace the input notice, unless it reports an unknown delivery or why input is stopped.
    fn warn(&mut self, notice: &'static str) {
        if !self.delivery_unknown() && !self.refused() {
            self.notice = Some(notice);
        }
    }

    /// Input was refused for want of room: what is typed next would follow a gap.
    fn refuse(&mut self) {
        self.warn(INPUT_FULL);
        self.stale_holds = true;
        self.pressed = None;
        if self.input != InputState::Blocked && !self.refused() {
            self.input = InputState::Refused(Occurrence::fresh());
        }
    }

    /// Whether input waits for the user to check the line.
    pub fn refused(&self) -> bool {
        matches!(self.input, InputState::Refused(_))
    }
}

/// The exact pane, however its attachment or its session's name changes.
#[derive(Clone, PartialEq, Eq)]
pub struct PaneIdentity {
    remote: String,
    daemon: String,
    session: String,
    runtime: String,
    pane: String,
}

impl PaneIdentity {
    /// The identity of `pane`.
    pub fn of(pane: &PaneView) -> Self {
        Self {
            remote: pane.remote.clone(),
            daemon: pane.session.daemon_id.clone(),
            session: pane.session.session_id.clone(),
            runtime: pane.session.session_instance_id.clone(),
            pane: pane.pane_id.clone(),
        }
    }

    /// Whether it is `pane`, without copying anything: this is asked after every key and event.
    pub fn is(&self, pane: &PaneView) -> bool {
        self.pane == pane.pane_id
            && self.runtime == pane.session.session_instance_id
            && self.session == pane.session.session_id
            && self.daemon == pane.session.daemon_id
            && self.remote == pane.remote
    }

    /// Whether it no longer runs, going by a `catalog` just read from `remote`.
    fn ended(&self, remote: &str, catalog: &PaneCatalog) -> bool {
        let live = &catalog.session;
        self.remote == remote
            && (self.daemon != live.daemon_id
                || self.session == live.session_id
                    && (self.runtime != live.session_instance_id
                        || !(catalog.workspaces.iter())
                            .flat_map(|workspace| &workspace.panes)
                            .any(|entry| entry.pane_id == self.pane)))
    }
}

/// One appearance of something on screen, unlike any other, even of the same content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Occurrence(u64);

impl Occurrence {
    /// An appearance that hasn't been seen before.
    pub fn fresh() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

impl std::fmt::Display for Occurrence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// A picker-owned catalog request. The worker holds only the cancellation signal.
#[derive(Debug)]
pub(crate) struct AgentCatalogRead {
    /// Identifies the only reply that can enable this picker.
    pub(crate) generation: u64,
    cancel: Cancellation,
}

impl PartialEq for AgentCatalogRead {
    fn eq(&self, other: &Self) -> bool {
        self.generation == other.generation
    }
}

impl Drop for AgentCatalogRead {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// The host catalog or launch phase of a managed-agent picker.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum AgentChoices {
    /// Reading the host catalog for this opening.
    Loading(Arc<AgentCatalogRead>),
    /// The exact kinds reported by the host.
    Ready(Vec<HarnessKind>),
    /// A single launch was requested and its outcome is pending.
    Starting,
    /// The launch was accepted. This exact pane may be opened if the picker is still current.
    Confirmed(String),
    /// There is no actionable catalog; show why.
    Failed(String),
}

/// One opening of the picker for an exact workspace of the presented visit.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentPicker {
    visit: Occurrence,
    workspace: String,
    /// Workspace display name.
    pub(crate) workspace_name: String,
    /// Whether there are choices to show and, if not, why.
    pub(crate) choices: AgentChoices,
}

/// A modal dialog.
#[derive(Clone, Debug, PartialEq)]
pub enum Modal {
    /// Compare and trust a probed host fingerprint.
    Verify {
        /// Remote ID.
        remote: String,
        /// The probed key.
        key: HostKey,
        /// This question; an answer to it is an answer to no other.
        form: Occurrence,
    },
    /// Sign in with an SSH password, optionally installing the device key.
    Password {
        /// Remote ID.
        remote: String,
        /// Install the device key.
        install: bool,
        /// This form; what is typed into it belongs to no other.
        form: Occurrence,
    },
    /// Name a new workspace.
    NewWorkspace {
        /// Validation or creation error.
        error: Option<String>,
        /// This opening of the form, whatever error it shows.
        form: Occurrence,
    },
    /// Pick one of the selected workspace's host-managed harnesses.
    NewAgent {
        /// Workspace and picker state for this opening.
        picker: AgentPicker,
        /// This picker only; never reused on reopening.
        form: Occurrence,
    },
    /// Replace a saved profile.
    ReplaceProfile {
        /// This question; an answer to it is an answer to no other.
        form: Occurrence,
    },
}

/// Host profile editor state. Field text lives with the views.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Editor {
    /// The remote being edited, or `None` when adding.
    pub editing: Option<String>,
    /// Advanced options disclosure.
    pub advanced: bool,
    /// A save is in flight.
    pub saving: bool,
    /// The change that save waits for.
    receipt: u64,
    /// Why the last validation or save failed.
    pub error: Option<String>,
}

/// The text of the host profile form.
pub struct ProfileFields<'a> {
    /// DNS name or IP, optionally with `:port`.
    pub address: &'a str,
    /// SSH account.
    pub username: &'a str,
    /// Remote `bkpr` executable; empty uses `bkpr` from PATH.
    pub binary: &'a str,
    /// Optional pasted OpenSSH host public key line.
    pub pin: &'a str,
}

impl Modal {
    /// Which appearance this is; its like, opened again, is another.
    pub fn form(&self) -> Occurrence {
        match self {
            Self::Verify { form, .. }
            | Self::Password { form, .. }
            | Self::NewWorkspace { form, .. }
            | Self::NewAgent { form, .. }
            | Self::ReplaceProfile { form } => *form,
        }
    }
}

/// A displayed role approval.
#[derive(Clone, Debug)]
pub struct Approval {
    /// Remote ID.
    pub remote: String,
    /// Session ID.
    pub session_id: String,
    /// `user@address › session › workspace`.
    pub context: String,
    /// The approval.
    pub approval: RoleApproval,
}

/// The platform's own download destination.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Downloads {
    /// The folder the user chose, or empty.
    pub folder: String,
    /// Whether the system Downloads folder is available without choosing one.
    pub system: bool,
}

/// Number of retained session visits per app.
const RETAINED_VISITS: usize = 4;

/// What the user does first without a device key.
const KEY_NEEDED: &str = "Create a device key, then authorize its public key on your SSH host.";
const ONE_HOST_KEY: &str = "Finish checking the other remote’s host key first";
const HOST_KEY_UNSEEN: &str =
    "The host key wasn’t shown because another question was open. Retry to check it.";

/// All presentation-independent state of the client.
pub struct Model {
    /// The device SSH identity.
    pub key: Load<Option<DeviceKey>>,
    key_absence_unconfirmed: bool,
    /// Whether the device identity can be created here.
    pub can_create_key: bool,
    /// A key operation is in flight.
    pub key_busy: bool,
    /// Key deletion confirmation is open.
    pub confirm_forget: bool,
    /// Remotes in display order.
    pub remotes: Vec<Remote>,
    /// Whether the saved remotes were read.
    pub hosts_loaded: bool,
    /// Whether remotes can be saved.
    pub can_save: bool,
    /// The remote whose delete confirmation is open.
    pub confirm_delete: Option<String>,
    /// Manage page receipt or error. Why a remote is not connected is on its card instead.
    pub message: Option<(String, bool)>,
    /// The presented page.
    pub page: Page,
    /// The open modal.
    pub modal: Option<Modal>,
    /// Host profile editor.
    pub editor: Editor,
    /// Opened sessions, most recent first.
    pub visits: VecDeque<Visit>,
    /// The presented pane.
    pub pane: Option<PaneView>,
    /// The presented chat, kept after leaving it.
    pub chat: Option<Chat>,
    chat_from_home: bool,
    /// Chats of other remotes, kept with their drafts.
    parked: BTreeMap<String, Chat>,
    /// Pending role approvals.
    pub approvals: Vec<Approval>,
    /// The approval whose decision is in flight.
    pub deciding: Option<Approval>,
    /// Lets the decision in flight be sent.
    pub(crate) decision: Option<ConsentAccess>,
    /// Why role approvals or the last decision can't be relied on, until the user closes it.
    pub decision_notice: Option<Notice>,
    /// Clipboard requests of the presented pane.
    pub clipboard: Clipboard,
    /// Push pairing and tapped alerts.
    pub push: Push,
    /// Where downloads go, when the platform saves them itself.
    pub downloads: Option<Downloads>,
    /// Transient notice and its identity, such as "Message sent".
    toast: Option<(Occurrence, String)>,
    /// Whether the app is in the foreground.
    pub foreground: bool,
    /// The app came back; the presented page continues once its remote is connected again.
    returning: bool,
    /// Usage severity thresholds.
    pub thresholds: UsageThresholds,
    /// The glass appearance preference.
    pub appearance: GlassPreference,
    /// Whether the appearance preference is stored on this device.
    pub appearance_stored: bool,
    /// Whether a usable hardware keyboard types straight into the pane, without its composer.
    pub hardware_keyboard: bool,
    /// Why the last appearance write failed, or empty.
    pub appearance_status: String,
    /// Whether chat widgets can run here.
    pub widget_support: Support,
    approval_watches: BTreeMap<(String, String), ApprovalWatch>,
    /// Ends the connection of each remote, with any credential typed for it.
    connections: BTreeMap<String, Cancellation>,
    submit_receipts: Vec<(Occurrence, SubmitFate)>,
    /// The last pane watch that ran. The worker reports all it refused before another one runs.
    last_watch: Option<(u64, PaneIdentity)>,
    /// The panes that refused input since the user last checked their line.
    unchecked: Vec<PaneIdentity>,
    summary_in_flight: Option<(String, String, u64)>,
    generation: u64,
    out: Vec<Command>,
}

impl Default for Model {
    fn default() -> Self {
        Self::new()
    }
}

impl Model {
    /// An empty model on Home.
    pub fn new() -> Self {
        Self {
            key: Load::Idle,
            key_absence_unconfirmed: false,
            can_create_key: false,
            key_busy: false,
            confirm_forget: false,
            remotes: Vec::new(),
            hosts_loaded: false,
            can_save: false,
            confirm_delete: None,
            message: None,
            page: Page::Home,
            modal: None,
            editor: Editor::default(),
            visits: VecDeque::new(),
            pane: None,
            chat: None,
            chat_from_home: false,
            parked: BTreeMap::new(),
            approvals: Vec::new(),
            deciding: None,
            decision: None,
            decision_notice: None,
            clipboard: Clipboard::default(),
            push: Push::default(),
            downloads: None,
            toast: None,
            foreground: true,
            returning: false,
            thresholds: UsageThresholds::default(),
            appearance: appearance::defaults(),
            appearance_stored: false,
            hardware_keyboard: false,
            appearance_status: String::new(),
            widget_support: Support::Unknown,
            approval_watches: BTreeMap::new(),
            connections: BTreeMap::new(),
            submit_receipts: Vec::new(),
            last_watch: None,
            unchecked: Vec::new(),
            summary_in_flight: None,
            generation: 0,
            out: Vec::new(),
        }
    }

    /// Change the glass appearance, clamped to its ranges. With `store`, also persist it (when
    /// this device stores it); sliders store once on release rather than on every move.
    pub fn set_appearance(&mut self, appearance: GlassPreference, store: bool) {
        self.appearance = appearance.clamped(&RANGES);
        if store && self.appearance_stored {
            self.send(Command::SaveAppearance(self.appearance));
        }
    }

    /// Drain the commands queued by intents and events.
    pub fn take_commands(&mut self) -> Vec<Command> {
        std::mem::take(&mut self.out)
    }

    pub(crate) fn send(&mut self, command: Command) {
        self.out.push(command);
    }

    pub(crate) fn next(&mut self) -> u64 {
        self.generation += 1;
        self.generation
    }

    /// Device-key fingerprint scoping remote preferences.
    pub fn credential(&self) -> Option<String> {
        self.key
            .ready()
            .and_then(Option::as_ref)
            .map(|key| key.fingerprint.clone())
    }

    /// Look up a remote.
    pub fn remote(&self, id: &str) -> Option<&Remote> {
        self.remotes.iter().find(|remote| remote.id() == id)
    }

    /// Whether a remote's last verified list remains on screen without a live endpoint.
    pub fn remote_offline(&self, id: &str) -> bool {
        !self.reaches(id)
            && self
                .remote(id)
                .is_some_and(|remote| remote.sessions.is_some())
    }

    /// Whether the presented catalog was verified on the live endpoint and can authorize actions.
    pub fn visit_ready(&self) -> bool {
        self.visit()
            .is_some_and(|visit| visit.verified && self.reaches(&visit.remote))
    }

    pub(crate) fn remote_mut(&mut self, id: &str) -> Option<&mut Remote> {
        self.remotes.iter_mut().find(|remote| remote.id() == id)
    }

    /// Whether any switched-on remote is connecting or connected (key actions are refused).
    pub fn active(&self) -> bool {
        self.remotes
            .iter()
            .any(|remote| remote.enabled && !matches!(remote.conn, Conn::Off | Conn::Failed(_)))
    }

    /// The current visit.
    pub fn visit(&self) -> Option<&Visit> {
        self.visits.front()
    }

    fn visit_mut(&mut self) -> Option<&mut Visit> {
        self.visits.front_mut()
    }

    // ---- setup and device key -------------------------------------------------------------

    /// Read the device identity and saved remotes, for example at startup.
    pub fn load_setup(&mut self) {
        if matches!(self.key, Load::Idle) {
            self.key = Load::Loading;
        }
        self.confirm_forget = false;
        self.send(Command::LoadSetup);
    }

    /// Ask once whether widgets can run here. Until the answer, no Run is offered.
    pub fn find_widget_programs(&mut self) {
        self.send(Command::FindWidgetPrograms);
    }

    /// Create the device identity, or reload it after an error.
    pub fn manage_key(&mut self) {
        if self.key_busy {
            return;
        }
        if matches!(self.key, Load::Failed(_)) {
            self.confirm_forget = false;
            self.key_busy = true;
            self.send(Command::LoadSetup);
        } else if self.can_create_key && matches!(self.key, Load::Ready(None)) {
            self.key_busy = true;
            self.send(Command::CreateKey);
        }
    }

    /// Whether the latest lookup could not confirm absence and preserved the public export.
    pub fn key_absence_unconfirmed(&self) -> bool {
        matches!(self.key, Load::Failed(_)) && self.key_absence_unconfirmed
    }

    /// Whether the device key or its preserved export can be offered for deletion.
    pub fn can_forget_key(&self) -> bool {
        !self.key_busy
            && (matches!(self.key, Load::Ready(Some(_))) || self.key_absence_unconfirmed())
    }

    /// Open or close the key deletion confirmation, if deletion can be offered.
    pub fn toggle_forget(&mut self, open: bool) {
        self.confirm_forget = open && self.can_forget_key();
    }

    /// Delete the device key after confirmation; refused while a remote is active.
    pub fn forget_key(&mut self) {
        if !self.confirm_forget || !self.can_forget_key() || self.active() {
            return;
        }
        self.confirm_forget = false;
        self.key_busy = true;
        self.send(Command::ForgetKey);
    }

    // ---- navigation -----------------------------------------------------------------------

    /// Open Manage sessions and refresh connected remotes not waiting for an explicit retry.
    pub fn open_manage(&mut self) {
        if self.page != Page::Home {
            return;
        }
        self.cancel_tap();
        self.page = Page::Manage;
        self.message = None;
        let connected: Vec<String> = self
            .remotes
            .iter()
            .filter(|remote| remote.connected() && remote.session_refresh_error.is_none())
            .map(|remote| remote.id().to_owned())
            .collect();
        for remote in connected {
            self.refresh_sessions(&remote);
        }
        let mut waiting = self.remotes.iter().filter(|remote| remote.wants_password());
        if let (Some(remote), None) = (waiting.next(), waiting.next()) {
            let id = remote.id().to_owned();
            self.prompt_password(&id);
        }
    }

    /// Open Settings.
    pub fn open_settings(&mut self) {
        if self.page == Page::Home {
            self.cancel_tap();
            self.page = Page::Settings;
            self.push_changed();
        }
    }

    /// The page that Back reveals after closing any overlays.
    pub(crate) fn back_page(&self) -> Option<Page> {
        if self.page == Page::Chat && self.chat_from_home {
            Some(Page::Home)
        } else {
            self.page.parent()
        }
    }

    /// Navigate one level up, stopping work that belongs to the page being left. Returns
    /// whether anything happened.
    pub fn back(&mut self) -> bool {
        if self.cancel_tap() {
            return true;
        }
        if self.creating() || self.saving_profile() {
            return true;
        }
        if self.modal.take().is_some() {
            return true;
        }
        let Some(parent) = self.back_page() else {
            return false;
        };
        self.leave_page();
        match parent {
            Page::Home => self.arrive_home(),
            Page::Workspaces => self.show_overview(),
            _ => self.page = parent,
        }
        true
    }

    /// Show the current visit immediately, then refresh it on the live endpoint.
    pub(crate) fn show_overview(&mut self) {
        self.page = Page::Workspaces;
        self.returning = self
            .visit()
            .is_some_and(|visit| !self.reaches(&visit.remote));
        self.refresh_visit();
    }

    /// Leave whatever is open for Home.
    pub(crate) fn go_home(&mut self) {
        self.modal = None;
        if self.page != Page::Home {
            self.leave_page();
            self.arrive_home();
        }
    }

    fn arrive_home(&mut self) {
        self.page = Page::Home;
        self.returning = false;
        self.end_alert_visits(None);
        self.reset_summaries();
        self.pump();
    }

    /// Retire the presented route before committing a verified alert's own Back hierarchy.
    pub(crate) fn leave_for_alert(&mut self, host: &str) {
        self.leave_page();
        if let Some(chat) = &mut self.chat {
            chat.editor = None;
        }
        self.modal = None;
        self.returning = false;
        self.end_alert_visits(Some(host));
        if self
            .remote(host)
            .is_some_and(|remote| remote.password_visit)
        {
            self.forget_remote_data(host);
            self.close_connection(host);
            self.reconcile_approvals();
        }
    }

    /// Stop the work that belongs to the presented page.
    pub(crate) fn leave_page(&mut self) {
        match self.page {
            Page::Home => {}
            Page::Settings => self.push.close(),
            Page::Manage => {
                self.confirm_delete = None;
                self.confirm_forget = false;
            }
            Page::Profile => self.editor = Editor::default(),
            Page::Workspaces => {
                if let Some(visit) = self.visit_mut() {
                    visit.retire_usage();
                }
                self.send(Command::StopUsage);
            }
            Page::Pane => self.leave_pane(),
            Page::Chat => {
                if let Some(chat) = &mut self.chat {
                    chat.leave();
                }
                self.send(Command::StopChat);
            }
        }
    }

    fn leave_pane(&mut self) {
        self.clipboard.interrupt();
        let Some(pane) = self.pane.take() else {
            return;
        };
        if let Some(notice) = pane.retirement_notice() {
            self.show_toast(notice);
        }
        if pane.input == InputState::Enabled || pane.refused() {
            self.send(Command::PaneInput {
                generation: pane.generation,
                input: PaneInput::Disable,
                submit: None,
            });
        }
        self.send(Command::StopPane);
    }

    // ---- remotes --------------------------------------------------------------------------

    fn set_hosts(&mut self, hosts: Vec<HostEntry>) {
        let credential = self.credential();
        let mut previous: BTreeMap<_, _> = std::mem::take(&mut self.remotes)
            .into_iter()
            .map(|remote| (remote.id().to_owned(), remote))
            .collect();
        for host in hosts {
            let old = previous.remove(&host.id);
            let mut remote = Remote::new(host, credential.as_deref(), old.as_ref());
            if let Some(old) = old {
                let same_scope = match (&old.host.saved, &remote.host.saved) {
                    (Some(old), Some(new)) => old.same_enrollment(new),
                    (None, None) => old.host.profile == remote.host.profile,
                    _ => false,
                };
                if same_scope && (!old.enabled || remote.enabled) {
                    remote = Remote {
                        host: remote.host,
                        enabled: remote.enabled,
                        picks: remote.picks,
                        ..old
                    };
                } else if old.conn != Conn::Off || old.sessions.is_some() {
                    self.disconnect(remote.id());
                }
            }
            self.remotes.push(remote);
        }
        for (id, old) in previous {
            if old.conn != Conn::Off || old.sessions.is_some() {
                self.disconnect(&id);
            }
        }
        let remotes = &self.remotes;
        (self.unchecked).retain(|pane| remotes.iter().any(|remote| remote.id() == pane.remote));
        self.push_hosts_changed();
        self.reconcile();
    }

    /// Start or stop connections so they follow the durable switches.
    pub(crate) fn reconcile(&mut self) {
        let Some(credential) = self.credential() else {
            return;
        };
        if !self.foreground {
            return;
        }
        let ids: Vec<String> = self
            .remotes
            .iter()
            .map(|remote| remote.id().to_owned())
            .collect();
        for id in ids {
            let remote = self.remote(&id).expect("listed remote");
            let wanted = remote.enabled || remote.visiting;
            let start = wanted && remote.host.verified() && remote.conn == Conn::Off;
            let stop = !wanted && !matches!(remote.conn, Conn::Off | Conn::Probing);
            if start {
                self.connect(&id, credential.clone(), None, false);
            } else if stop {
                self.disconnect(&id);
            }
        }
        self.reconcile_approvals();
        self.pump();
    }

    /// Close a remote's connection and forget its lists, visits, chat and drafts.
    pub(crate) fn disconnect(&mut self, id: &str) {
        if self.presents(id) {
            self.show_failure(id);
        }
        self.forget_remote_data(id);
        self.close_connection(id);
    }

    fn forget_remote_data(&mut self, id: &str) {
        self.parked.remove(id);
        self.chat.take_if(|chat| chat.place.remote == id);
        self.visits.retain(|visit| visit.remote != id);
        self.unchecked.retain(|pane| pane.remote != id);
        if let Some(remote) = self.remote_mut(id) {
            remote.sessions = None;
            remote.session_refresh_error = None;
            remote.summaries.clear();
            remote.stale.clear();
            remote.password_attempt = false;
            remote.password_visit = false;
            remote.visiting = false;
        }
    }

    fn close_connection(&mut self, id: &str) {
        self.end_connection(id);
        self.invalidate_remote_reads(id);
        if let Some(remote) = self.remote_mut(id) {
            remote.retire_endpoint();
        }
        if (self.deciding.as_ref()).is_some_and(|deciding| deciding.remote == id) {
            self.revoke_decision();
        }
        self.send(Command::Disconnect(id.to_owned()));
    }

    fn invalidate_remote_reads(&mut self, id: &str) {
        self.supersede_summary(id);
        if let Some(remote) = self.remote_mut(id) {
            remote.refreshing_sessions = false;
            remote.generation = 0;
            remote.mark_summaries_stale();
        }
        for visit in self.visits.iter_mut().filter(|visit| visit.remote == id) {
            visit.invalidate();
        }
        self.reconcile_agent_picker();
    }

    /// Stop a remote's connection attempt and forget a password typed for it, before the worker
    /// gets to it.
    pub(crate) fn end_connection(&mut self, id: &str) {
        if let Some(connection) = self.connections.remove(id) {
            connection.cancel();
        }
    }

    fn connect(&mut self, id: &str, fingerprint: String, password: Option<String>, install: bool) {
        if password.is_some() {
            self.forget_remote_data(id);
        }
        let generation = self.next();
        let Some(remote) = self.remote_mut(id) else {
            return;
        };
        remote.generation = generation;
        remote.password_attempt = password.is_some();
        remote.password_visit = password.is_some() && !install;
        remote.conn = Conn::Connecting(if password.is_some() {
            "Signing in to SSH…".into()
        } else {
            "Reading sessions…".into()
        });
        let host = Box::new(remote.host.clone());
        self.end_connection(id);
        let cancel = Cancellation::new();
        self.connections.insert(id.to_owned(), cancel.clone());
        self.send(Command::Connect {
            generation,
            host,
            fingerprint,
            password,
            install,
            cancel,
        });
    }

    /// A host key is being read or waits for an answer.
    fn verifying(&self) -> bool {
        matches!(self.modal, Some(Modal::Verify { .. }))
            || self
                .remotes
                .iter()
                .any(|remote| matches!(remote.conn, Conn::Probing))
    }

    /// Flip a remote's connection switch. An unpinned remote first shows its fingerprint, one
    /// remote at a time.
    pub fn toggle_connection(&mut self, id: &str, enabled: bool) {
        let Some(credential) = self.credential() else {
            self.message = Some((KEY_NEEDED.into(), true));
            return;
        };
        let Some(remote) = self.remote(id) else {
            return;
        };
        if enabled && !remote.host.verified() {
            if matches!(remote.conn, Conn::Probing) {
                return;
            }
            if self.verifying() {
                self.message = Some((ONE_HOST_KEY.into(), true));
                return;
            }
            let generation = self.next();
            let remote = self.remote_mut(id).expect("remote");
            remote.generation = generation;
            remote.conn = Conn::Probing;
            let address = remote.host.profile.address().clone();
            self.send(Command::Probe {
                remote: id.to_owned(),
                generation,
                address,
            });
            return;
        }
        match remote.host.saved.clone() {
            Some(saved) => {
                let generation = self.next();
                self.send(Command::Store {
                    generation,
                    change: Change::Enable {
                        saved,
                        credential,
                        enabled,
                    },
                });
            }
            None => {
                let remote = self.remote_mut(id).expect("remote");
                remote.enabled = enabled;
                if !enabled {
                    remote.visiting = false;
                    self.disconnect(id);
                }
                self.reconcile();
            }
        }
    }

    /// Retry discovery, or refresh the sessions again without replacing a valid endpoint.
    pub fn retry(&mut self, id: &str) {
        if !self.foreground {
            return;
        }
        let Some(remote) = self.remote(id) else {
            return;
        };
        if remote.connected() && remote.session_refresh_error.is_some() {
            self.refresh_sessions(id);
        } else if matches!(remote.conn, Conn::Failed(_)) {
            let Some(credential) = self.credential() else {
                return;
            };
            if remote.host.verified() {
                self.connect(id, credential, None, false);
            } else {
                self.toggle_connection(id, true);
            }
        }
    }

    fn refresh_sessions(&mut self, id: &str) {
        if !self.reaches(id)
            || self
                .remote(id)
                .is_some_and(|remote| remote.refreshing_sessions)
        {
            return;
        }
        let generation = self.next();
        let remote = self.remote_mut(id).expect("listed remote");
        remote.generation = generation;
        remote.refreshing_sessions = true;
        self.send(Command::ListSessions {
            remote: id.to_owned(),
            generation,
        });
    }

    /// Answer the fingerprint verification.
    pub fn resolve_verification(&mut self, trust: bool) {
        let Some(Modal::Verify { remote, key, .. }) = self.modal.clone() else {
            return;
        };
        if trust && self.editor.saving {
            return;
        }
        self.modal = None;
        let credential = self.credential();
        let Some(entry) = self.remote_mut(&remote) else {
            return;
        };
        entry.conn = Conn::Off;
        if !trust {
            return;
        }
        match (entry.host.saved.clone(), credential) {
            (Some(saved), Some(credential)) => {
                let generation = self.next();
                self.send(Command::Store {
                    generation,
                    change: Change::Trust {
                        saved,
                        pin_line: key.pin_line,
                        credential,
                    },
                });
            }
            _ => self.message = Some(("This remote is no longer saved".into(), true)),
        }
    }

    /// Ask for the password of a remote that refused the device key, unless something else is open
    /// on Manage. Installing the key is the user's explicit choice.
    fn prompt_password(&mut self, id: &str) {
        if self.page == Page::Manage
            && self.modal.is_none()
            && !self.editor.saving
            && self.remote(id).is_some_and(Remote::wants_password)
        {
            self.modal = Some(Modal::Password {
                remote: id.to_owned(),
                install: false,
                form: Occurrence::fresh(),
            });
        }
    }

    /// Toggle "Install this device’s public key".
    pub fn toggle_install(&mut self) {
        if let Some(Modal::Password { install, .. }) = &mut self.modal {
            *install = !*install;
        }
    }

    /// Sign in with a password: install the key and reconnect with it, or connect for this
    /// visit only.
    pub fn submit_password(&mut self, password: String) {
        let Some(Modal::Password {
            remote, install, ..
        }) = self.modal.clone()
        else {
            return;
        };
        let Some(credential) = self.credential() else {
            return;
        };
        if password.is_empty() {
            return;
        }
        self.modal = None;
        self.connect(&remote, credential, Some(password), install);
    }

    /// Attach or detach a session on Home.
    pub fn toggle_session(&mut self, id: &str, session_id: &str, enabled: bool) {
        let credential = self.credential();
        let Some(remote) = self.remote_mut(id) else {
            return;
        };
        if !remote.connected()
            || remote.refreshing_sessions
            || remote.session_refresh_error.is_some()
        {
            return;
        }
        match (remote.host.saved.clone(), credential) {
            (Some(saved), Some(credential)) => {
                let generation = self.next();
                self.send(Command::Store {
                    generation,
                    change: Change::Session {
                        saved,
                        credential,
                        session: session_id.to_owned(),
                        enabled,
                    },
                });
            }
            _ => {
                remote.picks.retain(|pick| pick != session_id);
                if enabled {
                    remote.picks.push(session_id.to_owned());
                }
                self.reconcile_approvals();
                self.pump();
            }
        }
    }

    /// Open or close a remote's delete confirmation.
    pub fn confirm_delete(&mut self, id: Option<&str>) {
        self.confirm_delete = id.map(str::to_owned);
    }

    /// Delete a saved remote after confirmation.
    pub fn delete_remote(&mut self, id: &str) {
        self.confirm_delete = None;
        let Some(saved) = self.remote(id).and_then(|remote| remote.host.saved.clone()) else {
            self.message = Some(("This remote is no longer saved".into(), true));
            return;
        };
        self.push_host_invalid(id);
        self.disconnect(id);
        self.reconcile_approvals();
        let generation = self.next();
        self.send(Command::Store {
            generation,
            change: Change::Remove(saved),
        });
        self.message = Some((
            "Remote deleted. Your device key is unchanged.".into(),
            false,
        ));
    }

    /// Open the profile editor for a new remote, or for `id`.
    pub fn edit_remote(&mut self, id: Option<&str>) -> Option<HostEntry> {
        if self.page != Page::Manage || !self.can_save {
            return None;
        }
        let entry = id
            .and_then(|id| self.remote(id))
            .map(|remote| remote.host.clone());
        if id.is_some() && entry.is_none() {
            self.message = Some(("This remote is no longer saved".into(), true));
            return None;
        }
        self.editor = Editor {
            editing: entry.as_ref().map(|entry| entry.id.clone()),
            ..Editor::default()
        };
        self.page = Page::Profile;
        entry
    }

    /// Open or close the editor's advanced options.
    pub fn toggle_advanced(&mut self) {
        self.editor.advanced = !self.editor.advanced;
    }

    /// Validate and save the edited profile. Editing asks for confirmation first.
    pub fn save_profile(&mut self, fields: &ProfileFields<'_>, confirmed: bool) {
        if self.editor.saving {
            return;
        }
        let profile = match HostProfile::new(
            fields.address.trim(),
            fields.username.trim(),
            fields.binary.trim(),
            fields.pin.trim(),
        ) {
            Ok(profile) => profile,
            Err(error) => {
                self.editor.error = Some(format!("Host settings: {error:#}"));
                return;
            }
        };
        let change = match self.editor.editing.clone() {
            None => Change::Add(profile),
            Some(id) => {
                let Some(saved) = self
                    .remote(&id)
                    .and_then(|remote| remote.host.saved.clone())
                else {
                    self.editor.error = Some("This remote is no longer saved".into());
                    return;
                };
                if !confirmed {
                    self.modal = Some(Modal::ReplaceProfile {
                        form: Occurrence::fresh(),
                    });
                    return;
                }
                self.push_host_invalid(&id);
                self.disconnect(&id);
                self.reconcile_approvals();
                Change::Replace(saved, profile)
            }
        };
        self.modal = None;
        self.editor.saving = true;
        self.editor.error = None;
        let generation = self.next();
        self.editor.receipt = generation;
        self.send(Command::Store { generation, change });
    }

    // ---- Home summaries and approvals -----------------------------------------------------

    /// Read every shown session's summary again; the last one stays up meanwhile.
    fn reset_summaries(&mut self) {
        for remote in &mut self.remotes {
            remote.mark_summaries_stale();
        }
    }

    /// Read the next pending Home summary of a connected remote, one at a time, only on Home in
    /// the foreground.
    fn pump(&mut self) {
        if self.page != Page::Home || !self.foreground || self.summary_in_flight.is_some() {
            return;
        }
        let mut connected = self.remotes.iter().filter(|remote| remote.connected());
        let next = connected.find_map(|remote| {
            remote.shown_sessions().find_map(|session| {
                (remote.stale.contains(&session.session_id)
                    || !remote.summaries.contains_key(&session.session_id))
                .then(|| (remote.id().to_owned(), session.clone()))
            })
        });
        if let Some((remote, session)) = next {
            let generation = self.next();
            self.summary_in_flight = Some((remote.clone(), session.session_id.clone(), generation));
            self.send(Command::Summary {
                remote,
                generation,
                session,
            });
        }
    }

    pub(crate) fn reconcile_approvals(&mut self) {
        self.update_approvals(None);
    }

    /// Reconcile against a fresh session list, restarting any ended watches it still contains.
    pub(crate) fn refresh_approvals(&mut self, remote: &str) {
        self.update_approvals(Some(remote));
    }

    fn update_approvals(&mut self, listed: Option<&str>) {
        let wanted: BTreeMap<(String, String), SessionEntry> = if self.foreground {
            self.remotes
                .iter()
                .filter(|remote| remote.connected())
                .flat_map(|remote| {
                    remote
                        .shown()
                        .into_iter()
                        .map(|session| {
                            (
                                (remote.id().to_owned(), session.session_id.clone()),
                                session.clone(),
                            )
                        })
                        .collect::<Vec<_>>()
                })
                .collect()
        } else {
            BTreeMap::new()
        };
        let stale: Vec<(String, String)> = self
            .approval_watches
            .iter()
            .filter(|(key, watch)| {
                (wanted.get(*key)).is_none_or(|session| session.daemon_id != watch.daemon_id)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale {
            self.stop_approvals(key);
        }
        for (key, session) in wanted {
            if self
                .approval_watches
                .get(&key)
                .is_some_and(|watch| !watch.ended || listed != Some(key.0.as_str()))
            {
                continue;
            }
            let generation = self.next();
            if let Some(watch) = self.approval_watches.get_mut(&key) {
                watch.generation = generation;
                watch.ended = false;
                self.send(Command::StopApprovals {
                    remote: key.0.clone(),
                    session_id: key.1.clone(),
                });
            } else {
                let watch = ApprovalWatch {
                    generation,
                    daemon_id: session.daemon_id.clone(),
                    ended: false,
                    reported_error: None,
                };
                self.approval_watches.insert(key.clone(), watch);
            }
            self.send(Command::WatchApprovals {
                remote: key.0,
                generation,
                session,
            });
        }
    }

    fn stop_approvals(&mut self, key: (String, String)) {
        self.approval_watches.remove(&key);
        let (remote, session_id) = key;
        self.approvals
            .retain(|approval| approval.remote != remote || approval.session_id != session_id);
        self.send(Command::StopApprovals { remote, session_id });
    }

    /// The approval watch an event of `generation` belongs to, unless it was replaced.
    fn approval_watch(
        &mut self,
        remote: &str,
        session_id: &str,
        generation: u64,
    ) -> Option<&mut ApprovalWatch> {
        self.approval_watches
            .get_mut(&(remote.to_owned(), session_id.to_owned()))
            .filter(|watch| watch.generation == generation)
    }

    // ---- workspaces -----------------------------------------------------------------------

    /// Whether commands reach `remote`.
    fn reaches(&self, remote: &str) -> bool {
        self.foreground && self.remote(remote).is_some_and(Remote::connected)
    }

    /// Navigate to one attached session, optionally with one workspace expanded. Reuse its
    /// cached content without keeping the Back target of the route this replaces.
    pub fn open_session(&mut self, remote: &str, session_id: &str, workspace: Option<&str>) {
        let Some(session) = self.remote(remote).and_then(|entry| {
            entry
                .sessions
                .iter()
                .flatten()
                .find(|session| session.session_id == session_id)
                .cloned()
        }) else {
            return;
        };
        if !session.running {
            return;
        }
        self.cancel_tap();
        if self.page != Page::Workspaces
            || self.visit().is_none_or(|visit| {
                visit.remote != remote || visit.session.session_id != session_id
            })
        {
            self.leave_page();
        }
        let mut visit = self
            .take_visit(remote, session_id)
            .filter(|visit| visit.session.daemon_id == session.daemon_id)
            .unwrap_or_else(|| Visit::new(remote, session.clone()));
        visit.session = session;
        if let Some(workspace) = workspace {
            visit.expanded.insert(workspace.to_owned());
        }
        self.present_visit(visit);
        self.returning = !self.reaches(remote);
        self.refresh_visit();
    }

    fn refresh_visit(&mut self) {
        let Some(visit) = self.visit().filter(|visit| self.reaches(&visit.remote)) else {
            return;
        };
        if !visit.refreshing {
            let remote = visit.remote.clone();
            let session = visit.session.clone();
            let generation = self.next();
            let visit = self.visit_mut().expect("presented visit");
            visit.generation = generation;
            visit.refreshing = true;
            visit.status = visit
                .catalog
                .as_ref()
                .map(|_| "Refreshing workspaces…".into());
            self.send(Command::OpenSession {
                remote,
                generation,
                session,
            });
        }
        if self.visit_ready() {
            self.start_usage();
        }
    }

    /// Take the retained visit of one session.
    pub(crate) fn take_visit(&mut self, remote: &str, session_id: &str) -> Option<Visit> {
        let position = self
            .visits
            .iter()
            .position(|visit| visit.remote == remote && visit.session.session_id == session_id)?;
        self.visits.remove(position)
    }

    /// Present a verified alert visit instead of any summary pending for its remote.
    pub(crate) fn show_visit(&mut self, visit: Visit) {
        self.supersede_summary(&visit.remote);
        self.present_visit(visit);
    }

    fn present_visit(&mut self, mut visit: Visit) {
        if matches!(self.modal, Some(Modal::NewAgent { .. })) {
            self.modal = None;
        }
        visit.occurrence = Occurrence::fresh();
        self.visits.push_front(visit);
        self.visits.truncate(RETAINED_VISITS);
        self.page = Page::Workspaces;
    }

    pub(crate) fn start_usage(&mut self) {
        let Some(visit) = self
            .visit()
            .filter(|visit| visit.verified && visit.usage.generation == 0)
        else {
            return;
        };
        let Some(session) = visit.info().cloned() else {
            return;
        };
        let remote = visit.remote.clone();
        let generation = self.next();
        let usage = &mut self.visit_mut().expect("presented visit").usage;
        usage.generation = generation;
        usage.current = false;
        usage.error = None;
        self.send(Command::WatchUsage {
            remote,
            generation,
            session,
        });
    }

    /// Expand or collapse a workspace card.
    pub fn toggle_workspace(&mut self, workspace: &str) {
        if let Some(visit) = self.visit_mut()
            && !visit.expanded.remove(workspace)
        {
            visit.expanded.insert(workspace.to_owned());
        }
    }

    /// Open the quota details of the tile at `index`, or close them with `None`. Returns whether
    /// anything changed.
    pub fn open_usage(&mut self, index: Option<usize>) -> bool {
        let Some(visit) = self.visit_mut() else {
            return false;
        };
        let changed = visit.usage.open != index;
        visit.usage.open = index;
        if index.is_some() {
            visit.usage.sources = false;
        }
        changed
    }

    /// Switch the open details between the summary and its original observations.
    pub fn toggle_usage_sources(&mut self) {
        if let Some(visit) = self.visit_mut() {
            visit.usage.sources = !visit.usage.sources;
        }
    }

    /// Refresh the visible usage rows' relative times; returns the next deadline in ms.
    pub fn refresh_usage_time(&mut self, now_ms: u64) -> Option<u64> {
        let usage = &mut self.visits.front_mut()?.usage;
        let (sources, open) = (usage.sources && usage.open.is_some(), usage.open);
        usage
            .projection
            .as_mut()
            .and_then(|projection| projection.refresh_time(now_ms, sources, open))
    }

    /// Whether a shell or workspace creation must be awaited before going Back. An agent launch
    /// still delivers its result after the picker is dismissed.
    pub fn creating(&self) -> bool {
        self.page == Page::Workspaces
            && self.visit().is_some_and(|visit| {
                visit.creation == Creation::Creating
                    && visit
                        .creation_request
                        .as_ref()
                        .is_none_or(|request| request.agent.is_none())
            })
    }

    /// Put the presented session's creation in `creation`.
    #[cfg(test)]
    pub(crate) fn set_creation(&mut self, creation: Creation) {
        self.visit_mut().expect("session").creation = creation;
    }

    /// Apply `view` as the presented session's usage watch would.
    #[cfg(test)]
    pub(crate) fn receive_usage(&mut self, view: UsageView) {
        let generation = self.visit().expect("session").usage.generation;
        assert_ne!(generation, 0);
        self.apply(Event::Usage {
            generation,
            result: Ok(view),
        });
    }

    /// Whether the presented profile is being saved, which Back has to wait for.
    pub fn saving_profile(&self) -> bool {
        self.page == Page::Profile && self.editor.saving
    }

    /// Whether the presented live session can accept a new creation.
    pub(crate) fn creation_allowed(&self) -> bool {
        self.page == Page::Workspaces
            && self.visit_ready()
            && self.visit().is_some_and(|visit| {
                !matches!(visit.creation, Creation::Creating | Creation::Unknown(_))
            })
    }

    fn begin_creation(&mut self, agent: Option<AgentLaunch>) -> (u64, String, SessionInfo) {
        let generation = self.next();
        let visit = self.visits.front_mut().expect("visit");
        visit.creation = Creation::Creating;
        visit.creation_request = Some(CreationRequest { generation, agent });
        (
            generation,
            visit.remote.clone(),
            visit.info().cloned().expect("catalog"),
        )
    }

    /// Create a shell in one workspace.
    pub fn new_shell(&mut self, workspace: &str) {
        if !self.creation_allowed() {
            return;
        }
        let (generation, remote, session) = self.begin_creation(None);
        self.send(Command::Create {
            remote,
            generation,
            session,
            workspace: Some(workspace.to_owned()),
            name: None,
        });
    }

    /// Show a picker for one existing workspace and ask its host for the available harnesses.
    pub(crate) fn open_new_agent(&mut self, workspace: &str) {
        if self.modal.is_some() || !self.creation_allowed() {
            return;
        }
        let Some((visit, workspace_name)) = self.visit().and_then(|visit| {
            let workspace = visit
                .catalog
                .as_ref()?
                .workspaces
                .iter()
                .find(|entry| entry.workspace_id == workspace)?;
            Some((visit, workspace.workspace_name.clone()))
        }) else {
            return;
        };
        let remote = visit.remote.clone();
        let session = visit.info().cloned().expect("catalog");
        let occurrence = visit.occurrence;
        let generation = self.next();
        let cancel = Cancellation::new();
        self.modal = Some(Modal::NewAgent {
            picker: AgentPicker {
                visit: occurrence,
                workspace: workspace.to_owned(),
                workspace_name,
                choices: AgentChoices::Loading(Arc::new(AgentCatalogRead {
                    generation,
                    cancel: cancel.clone(),
                })),
            },
            form: Occurrence::fresh(),
        });
        self.send(Command::ListManagedHarnesses {
            remote,
            generation,
            session,
            cancel,
        });
    }

    fn agent_visit(&self, picker: &AgentPicker) -> Option<&Visit> {
        self.visit().filter(|visit| {
            self.page == Page::Workspaces
                && visit.occurrence == picker.visit
                && visit.verified
                && self.reaches(&visit.remote)
        })
    }

    fn agent_target_current(&self, picker: &AgentPicker) -> bool {
        self.agent_visit(picker)
            .and_then(|visit| visit.catalog.as_ref())
            .is_some_and(|catalog| {
                catalog
                    .workspaces
                    .iter()
                    .any(|workspace| workspace.workspace_id == picker.workspace)
            })
    }

    fn finish_agent_catalog(&mut self, generation: u64, result: Result<Vec<HarnessKind>, Fault>) {
        let Some(Modal::NewAgent { picker, .. }) = &self.modal else {
            return;
        };
        if !matches!(&picker.choices, AgentChoices::Loading(read) if read.generation == generation)
        {
            return;
        }
        let Some(visit) = self.agent_visit(picker) else {
            return;
        };
        match result {
            Err(Fault {
                kind: FaultKind::Refused,
                message,
            }) => {
                let remote = visit.remote.clone();
                let session = visit.session.session_id.clone();
                self.go_home();
                self.session_refused(&remote, &session, message);
            }
            Err(Fault {
                kind: kind @ (FaultKind::Authority | FaultKind::Password | FaultKind::SessionList),
                message,
            }) => {
                let remote = visit.remote.clone();
                self.host_failed(
                    &remote,
                    format!("Could not list managed harnesses: {message}"),
                    kind,
                    false,
                );
            }
            result => {
                if let Some(Modal::NewAgent { picker, .. }) = &mut self.modal {
                    picker.choices = match result {
                        Ok(kinds) => AgentChoices::Ready(kinds),
                        Err(fault) => AgentChoices::Failed(fault.message),
                    };
                }
            }
        }
    }

    fn reconcile_agent_picker(&mut self) {
        let Some(Modal::NewAgent { picker, form }) = &self.modal else {
            return;
        };
        let stale = match picker.choices {
            AgentChoices::Loading(_) | AgentChoices::Ready(_) => !self.agent_target_current(picker),
            AgentChoices::Confirmed(_) => {
                if self.prompting() || self.alert_opening().is_some() {
                    self.modal = None;
                    return;
                }
                self.agent_visit(picker).is_none()
            }
            AgentChoices::Starting => !self.visits.iter().any(|visit| {
                visit
                    .creation_request
                    .as_ref()
                    .and_then(|request| request.agent.as_ref())
                    .is_some_and(|agent| agent.form == *form)
            }),
            AgentChoices::Failed(_) => false,
        };
        if stale && let Some(Modal::NewAgent { picker, .. }) = &mut self.modal {
            picker.choices = AgentChoices::Failed(AGENT_TARGET_CHANGED.into());
        }
    }

    /// Dispatch one selection of a still-current picker, only for a host-reported kind.
    pub(crate) fn start_agent(&mut self, kind: HarnessKind) {
        let Some(Modal::NewAgent { picker, form }) = &self.modal else {
            return;
        };
        if !self.agent_target_current(picker)
            || !self.creation_allowed()
            || !matches!(&picker.choices, AgentChoices::Ready(kinds) if kinds.contains(&kind))
        {
            return;
        }
        let form = *form;
        let workspace = picker.workspace.clone();
        let cancel = Cancellation::new();
        let (generation, remote, session) = self.begin_creation(Some(AgentLaunch {
            form,
            cancel: cancel.clone(),
        }));
        if let Some(Modal::NewAgent { picker, .. }) = &mut self.modal {
            picker.choices = AgentChoices::Starting;
        }
        self.send(Command::CreateAgent {
            remote,
            generation,
            session,
            workspace,
            kind,
            cancel,
        });
    }

    /// Open a fresh workspace form. Reopening it invalidates input meant for the previous form.
    pub fn open_new_workspace(&mut self) {
        if matches!(self.modal, None | Some(Modal::NewWorkspace { .. })) && self.creation_allowed()
        {
            self.modal = Some(Modal::NewWorkspace {
                error: None,
                form: Occurrence::fresh(),
            });
        }
    }

    /// Create the workspace of the open form, named `name`. The form stays open until the daemon
    /// accepts it.
    pub fn create_workspace(&mut self, name: &str) {
        let Some(Modal::NewWorkspace { error, .. }) = &mut self.modal else {
            return;
        };
        let name = name.trim();
        if name.is_empty() || name.chars().any(char::is_control) {
            *error = Some("Enter a workspace name.".into());
            return;
        }
        *error = None;
        if !self.creation_allowed() {
            return;
        }
        let (generation, remote, session) = self.begin_creation(None);
        self.send(Command::Create {
            remote,
            generation,
            session,
            workspace: None,
            name: Some(name.to_owned()),
        });
    }

    fn finish_creation(&mut self, generation: u64, outcome: CreationOutcome) {
        let Some(position) = self.visits.iter().position(|visit| {
            visit
                .creation_request
                .as_ref()
                .is_some_and(|request| request.generation == generation)
        }) else {
            return;
        };
        let request = self.visits[position]
            .creation_request
            .take()
            .expect("matched");
        let presented = position == 0 && self.page == Page::Workspaces;
        let agent_form = request.agent.as_ref().map(|agent| agent.form);
        let visit = &mut self.visits[position];
        let mut recheck = false;
        let mut confirmed = None;
        match outcome {
            CreationOutcome::Accepted { catalog, pane_id } => {
                visit.creation = Creation::Idle;
                if let Some(shown) = &visit.catalog
                    && same_runtime(&shown.session, &catalog.session)
                {
                    // The receipt is authenticated but does not verify a reconnected endpoint.
                    // A refresh in flight may have observed a revision newer than this receipt.
                    if shown.revision < catalog.revision {
                        visit.catalog = Some(catalog);
                    }
                    recheck = presented && !visit.verified;
                    confirmed = agent_form.map(|_| pane_id);
                } else if agent_form.is_some() {
                    visit.status = Some(AGENT_TARGET_CHANGED.into());
                }
                if presented
                    && agent_form.is_none()
                    && matches!(self.modal, Some(Modal::NewWorkspace { .. }))
                {
                    self.modal = None;
                }
            }
            CreationOutcome::Rejected(message) => {
                visit.creation = Creation::Failed(message);
            }
            CreationOutcome::Unknown(error) => {
                visit.supersede_read(None);
                visit.creation = Creation::Unknown(format!("{CREATION_UNKNOWN}\n{error}"));
            }
        }
        if let Some(Modal::NewAgent { picker, form }) = &mut self.modal
            && agent_form == Some(*form)
        {
            picker.choices = match confirmed {
                Some(pane_id) => AgentChoices::Confirmed(pane_id),
                None => AgentChoices::Failed(
                    visit
                        .creation
                        .error()
                        .unwrap_or(AGENT_TARGET_CHANGED)
                        .to_owned(),
                ),
            };
        }
        if recheck {
            self.refresh_visit();
        }
    }

    /// Open the exact confirmed pane if the origin is still current. The frontend calls this
    /// only when it is safe to leave the picker, not while predictive Back is unresolved.
    /// Returns whether a waiting confirmation was handled.
    pub(crate) fn open_confirmed_agent(&mut self) -> bool {
        let Some(Modal::NewAgent { mut picker, form }) = self.modal.take_if(|modal| {
            matches!(
                modal, Modal::NewAgent { picker, .. } if matches!(picker.choices, AgentChoices::Confirmed(_))
            )
        }) else {
            return false;
        };
        let current = self.agent_visit(&picker).is_some();
        if let AgentChoices::Confirmed(pane_id) = &picker.choices
            && current
            && self.try_open_pane(pane_id)
        {
            return true;
        }
        picker.choices = AgentChoices::Failed(if current {
            AGENT_PANE_GONE.into()
        } else {
            AGENT_TARGET_CHANGED.into()
        });
        self.modal = Some(Modal::NewAgent { picker, form });
        true
    }

    // ---- pane -----------------------------------------------------------------------------

    /// Open one pane of the current visit. Does nothing until its remote is connected.
    pub fn open_pane(&mut self, pane_id: &str) {
        self.try_open_pane(pane_id);
    }

    fn try_open_pane(&mut self, pane_id: &str) -> bool {
        let Some(visit) = self.visit().filter(|_| self.visit_ready()) else {
            return false;
        };
        let Some(catalog) = &visit.catalog else {
            return false;
        };
        let Some((workspace, entry)) = catalog.workspaces.iter().find_map(|workspace| {
            workspace
                .panes
                .iter()
                .find(|pane| pane.pane_id == pane_id)
                .map(|pane| (workspace, pane))
        }) else {
            return false;
        };
        let remote = visit.remote.clone();
        let session = catalog.session.clone();
        let session_name = visit.session.name.clone();
        let workspace_name = workspace.workspace_name.clone();
        let title = entry.title.clone();
        let generation = self.next();
        if let Some(visit) = self.visit_mut() {
            visit.supersede_read(Some(SHOWING_CACHED));
            visit.retire_usage();
        }
        self.send(Command::StopUsage);
        let mut pane = PaneView {
            remote: remote.clone(),
            generation,
            session: session.clone(),
            pane_id: pane_id.to_owned(),
            session_name,
            workspace_name,
            title,
            terminal: TerminalScreen::default(),
            running: false,
            paused: false,
            resumes: false,
            input: InputState::Off,
            status: Some("Opening pane…".into()),
            notice: None,
            stale_holds: false,
            pressed: None,
            pending: 0,
            submitting: None,
            viewport: None,
        };
        if self.unchecked.iter().any(|unchecked| unchecked.is(&pane)) {
            pane.refuse();
        }
        self.pane = Some(pane);
        self.page = Page::Pane;
        self.clipboard.open(generation);
        self.send(Command::WatchPane {
            remote,
            generation,
            session,
            pane_id: pane_id.to_owned(),
        });
        true
    }

    /// Re-attach a pane paused by backgrounding, once its remote is connected.
    pub fn resume_pane(&mut self) {
        let connected = (self.pane.as_ref()).is_some_and(|pane| self.reaches(&pane.remote));
        let generation = self.next();
        let Some(pane) = self.pane.as_mut().filter(|pane| pane.paused) else {
            return;
        };
        if !connected {
            pane.resumes = true;
            pane.status = Some(pane.explain("Reconnecting…"));
            self.returning = true;
            return;
        }
        pane.paused = false;
        pane.generation = generation;
        pane.running = false;
        pane.viewport = None;
        pane.status = Some("Opening pane…".into());
        pane.input = InputState::Off;
        pane.notice = None;
        if self.unchecked.iter().any(|unchecked| unchecked.is(pane)) {
            pane.refuse();
        }
        let command = Command::WatchPane {
            remote: pane.remote.clone(),
            generation,
            session: pane.session.clone(),
            pane_id: pane.pane_id.clone(),
        };
        self.clipboard.open(generation);
        self.send(command);
    }

    fn maybe_enable(&mut self) {
        let foreground = self.foreground && self.page == Page::Pane && self.modal.is_none();
        let Some(pane) = &mut self.pane else {
            return;
        };
        if foreground
            && pane.running
            && !pane.paused
            && pane.input == InputState::Off
            && pane.pending == 0
        {
            pane.input = InputState::Enabling;
            pane.status = Some("Enabling input…".into());
            let generation = pane.generation;
            self.send(Command::PaneInput {
                generation,
                input: PaneInput::Enable,
                submit: None,
            });
        }
    }

    /// Take input again after `refusal`, now that the user has checked what it left on the line.
    /// Does nothing while the pane is covered or its current contents are not shown, or until
    /// everything accepted before it has settled.
    pub fn continue_input(&mut self, refusal: Occurrence) {
        let shown = self.foreground && self.page == Page::Pane && self.modal.is_none();
        let Some(pane) = (self.pane.as_mut())
            .filter(|pane| pane.input == InputState::Refused(refusal) && pane.pending == 0)
            .filter(|pane| shown && pane.running && !pane.paused)
        else {
            return;
        };
        pane.input = InputState::Off;
        pane.notice = None;
        self.unchecked.retain(|unchecked| !unchecked.is(pane));
        self.maybe_enable();
    }

    /// The watch `generation` refused input, perhaps after its pane was left: stop input there until
    /// the user has checked the line.
    fn hold_input(&mut self, generation: u64) {
        let Some((_, owner)) = (self.last_watch.as_ref()).filter(|(watch, _)| *watch == generation)
        else {
            return;
        };
        if !self.unchecked.contains(owner) {
            self.unchecked.push(owner.clone());
        }
        if let Some(pane) = self.pane.as_mut().filter(|pane| owner.is(pane)) {
            pane.refuse();
        }
    }

    /// Whether a hardware keyboard's keys belong to the presented pane now, if only to be refused.
    pub fn pane_takes_keys(&self) -> bool {
        self.hardware_keyboard
            && self.page == Page::Pane
            && self.pane.as_ref().is_some_and(|pane| {
                (pane.input == InputState::Enabled || pane.refused())
                    && !pane.paused
                    && pane.terminal.frame().is_some()
            })
    }

    /// Send the input of a hardware `key`, or its `repeat` while held; returns whether it was sent.
    /// After a refusal, only the last key pressed since then repeats.
    pub fn pane_key(
        &mut self,
        input: PaneInput,
        key: Option<PhysicalKeyCode>,
        repeat: bool,
    ) -> bool {
        if let Some(pane) = &mut self.pane {
            if repeat {
                if pane.stale_holds && (key.is_none() || key != pane.pressed) {
                    return false;
                }
            } else if pane.input == InputState::Enabled {
                pane.pressed = key;
            }
        }
        self.pane_input(input)
    }

    /// Send one input action with a confirmed grant; returns whether it was sent.
    pub fn pane_input(&mut self, input: PaneInput) -> bool {
        match input {
            PaneInput::Submit(line) => self.submit_line(line).is_some(),
            input => self.admit_input(input, None),
        }
    }

    /// Submit one line with a confirmed grant. Returns the identity its receipt will carry (see
    /// [`Self::take_submit_receipts`]), or `None` if it was not sent.
    pub fn submit_line(&mut self, line: String) -> Option<Occurrence> {
        let submit = Occurrence::fresh();
        self.admit_input(PaneInput::Submit(line), Some(submit))
            .then_some(submit)
    }

    /// What became of submitted lines since the last call, including lines of panes that were
    /// left or reopened meanwhile.
    pub fn take_submit_receipts(&mut self) -> Vec<(Occurrence, SubmitFate)> {
        std::mem::take(&mut self.submit_receipts)
    }

    fn settle_submit(&mut self, submit: Option<Occurrence>, fate: SubmitFate) {
        let Some(id) = submit else {
            return;
        };
        self.submit_receipts.push((id, fate));
        if let Some(pane) = &mut self.pane
            && pane.submitting == submit
        {
            pane.submitting = None;
        }
    }

    fn admit_input(&mut self, input: PaneInput, submit: Option<Occurrence>) -> bool {
        let Some(pane) = &mut self.pane else {
            return false;
        };
        if pane.input != InputState::Enabled || pane.paused {
            pane.notice.get_or_insert(INPUT_NOT_READY);
            return false;
        }
        if submit.is_some() && pane.submitting.is_some() {
            pane.warn(SUBMIT_PENDING);
            return false;
        }
        if pane.pending >= 32 {
            let generation = pane.generation;
            self.hold_input(generation);
            return false;
        }
        if submit.is_some() {
            pane.submitting = submit;
        }
        pane.pending += 1;
        let generation = pane.generation;
        self.send(Command::PaneInput {
            generation,
            input,
            submit,
        });
        true
    }

    /// Report the terminal well's size in cells and pixels.
    pub fn pane_viewport(&mut self, size: Size) {
        let Some(pane) = &mut self.pane else {
            return;
        };
        if pane.viewport == Some(size) || pane.paused {
            return;
        }
        pane.viewport = Some(size);
        let generation = pane.generation;
        self.send(Command::Viewport {
            generation,
            size: Some(size),
            activate: false,
        });
    }

    /// A deliberate touch on the terminal claims its size.
    pub fn activate_pane(&mut self) {
        if let Some(pane) = &self.pane {
            let generation = pane.generation;
            let size = pane.viewport;
            self.send(Command::Viewport {
                generation,
                size,
                activate: true,
            });
        }
    }

    // ---- chat -----------------------------------------------------------------------------

    /// Return to the system Downloads folder, or let the user choose another.
    pub fn configure_downloads(&mut self, system: bool) {
        self.send(Command::ConfigureDownloads { system });
    }

    /// Open Chat from a displayed Home summary on a connected remote. A press for a
    /// replaced runtime, detached session or removed workspace is ignored.
    pub(crate) fn open_home_chat(
        &mut self,
        remote: &str,
        session_id: &str,
        instance: &str,
        workspace: &str,
    ) {
        if self.page != Page::Home || !self.reaches(remote) {
            return;
        }
        let Some(entry) = self.remote(remote).filter(|entry| entry.enabled) else {
            return;
        };
        let Some(
            summary @ Summary::Ready {
                session,
                workspaces,
                ..
            },
        ) = entry.summaries.get(session_id)
        else {
            return;
        };
        let Some(listed) = entry.shown_sessions().find(|listed| {
            listed.session_id == session_id && entry.home_chat_ready(listed, summary)
        }) else {
            return;
        };
        if session.session_instance_id != instance {
            return;
        }
        let Some((_, name, _)) = workspaces.iter().find(|(id, _, _)| id == workspace) else {
            return;
        };
        let place = Place {
            remote: remote.to_owned(),
            session: session.clone(),
            session_name: listed.name.clone(),
            workspace_id: workspace.to_owned(),
            workspace_name: name.clone(),
        };
        self.cancel_tap();
        self.present_chat(place, None, true);
    }

    /// Open a workspace's chat once its remote is connected.
    pub fn open_chat(&mut self, workspace: &str) {
        self.open_chat_at(workspace, None);
    }

    /// Open a workspace's chat once connected, on the message a notification points at if any.
    pub(crate) fn open_chat_at(&mut self, workspace: &str, target: Option<ChatTarget>) {
        let Some(visit) = self.visit().filter(|_| self.visit_ready()) else {
            return;
        };
        let Some(catalog) = &visit.catalog else {
            return;
        };
        let Some(entry) = catalog
            .workspaces
            .iter()
            .find(|entry| entry.workspace_id == workspace)
        else {
            return;
        };
        let place = Place {
            remote: visit.remote.clone(),
            session: catalog.session.clone(),
            session_name: visit.session.name.clone(),
            workspace_id: workspace.to_owned(),
            workspace_name: entry.workspace_name.clone(),
        };
        if let Some(visit) = self.visit_mut() {
            visit.supersede_read(Some(SHOWING_CACHED));
            visit.retire_usage();
        }
        self.send(Command::StopUsage);
        self.present_chat(place, target, false);
    }

    fn present_chat(&mut self, place: Place, target: Option<ChatTarget>, from_home: bool) {
        let remote = place.remote.clone();
        debug_assert!(
            (self.chat.as_ref()).is_none_or(|chat| chat.editor.is_none()),
            "chats open from Home and Workspaces, and the composer is lent only on Chat"
        );
        if let Some(other) = self.chat.take_if(|chat| chat.place.remote != remote) {
            self.parked.insert(other.place.remote.clone(), other);
        }
        let retained = self.chat.take().or_else(|| self.parked.remove(&remote));
        let mut chat = match retained {
            Some(mut chat)
                if chat.place.workspace_id == place.workspace_id
                    && same_runtime(&chat.place.session, &place.session) =>
            {
                chat.place = place;
                chat
            }
            Some(mut chat) => {
                chat.reset(place);
                chat
            }
            None => Chat::new(place, Composer::default()),
        };
        chat.password_visit = self
            .remote(&remote)
            .is_some_and(|entry| entry.password_visit);
        chat.occurrence = Occurrence::fresh();
        self.chat_from_home = from_home;
        self.page = Page::Chat;
        let generation = self.next();
        let commands = match target {
            Some(target) => chat.enter_at(generation, target),
            None => chat.enter(generation),
        };
        self.chat = Some(chat);
        self.out.extend(commands);
    }

    /// The kept chat of a remote, presented or not.
    fn chat_of(&mut self, remote: &str) -> Option<&mut Chat> {
        self.chat
            .as_mut()
            .filter(|chat| chat.place.remote == remote)
            .or_else(|| self.parked.get_mut(remote))
    }

    /// Drop what the kept chat of `remote` holds for sessions and workspaces that ended.
    pub(crate) fn reconcile_chats(&mut self, remote: &str) {
        self.reconcile_chat_sessions(remote);
        self.reconcile_chat_workspaces(remote);
    }

    /// Drop what the kept chat of `remote` holds for sessions that ended.
    fn reconcile_chat_sessions(&mut self, remote: &str) {
        let Some(sessions) = self.remote(remote).and_then(|entry| entry.sessions.clone()) else {
            return;
        };
        if let Some(chat) = self.chat_of(remote) {
            chat.composer.reconcile_sessions(|session, daemon| {
                sessions.iter().any(|entry| {
                    entry.session_id == session && entry.daemon_id.as_deref() == Some(daemon)
                })
            });
        }
    }

    /// Drop drafts of workspaces that left the listed session of `remote`.
    fn reconcile_chat_workspaces(&mut self, remote: &str) {
        let Some(catalog) = self
            .visit()
            .filter(|visit| visit.remote == remote)
            .and_then(|visit| visit.catalog.clone())
        else {
            return;
        };
        if let Some(chat) = self.chat_of(remote) {
            chat.composer.reconcile_workspaces(&catalog);
        }
    }

    /// Run a chat intent, forwarding its commands.
    pub fn with_chat(&mut self, intent: impl FnOnce(&mut Chat, u64) -> Vec<Command>) {
        let generation = self.next();
        if let Some(chat) = &mut self.chat {
            let commands = intent(chat, generation);
            self.out.extend(commands);
        }
    }

    /// Run a chat intent that starts reading from the chat's remote. Does nothing until that is
    /// connected.
    pub fn with_connected_chat(&mut self, intent: impl FnOnce(&mut Chat, u64) -> Vec<Command>) {
        if (self.chat.as_ref()).is_some_and(|chat| self.reaches(&chat.place.remote)) {
            self.with_chat(intent);
        }
    }

    // ---- lifecycle ------------------------------------------------------------------------

    /// The app went to the background or came back.
    pub fn set_foreground(&mut self, foreground: bool) {
        if self.foreground == foreground {
            return;
        }
        self.foreground = foreground;
        self.returning = false;
        if !foreground {
            // The worker may still be busy, so these take effect here rather than on `StopAll`.
            for connection in std::mem::take(&mut self.connections).into_values() {
                connection.cancel();
            }
            self.revoke_decision();
            self.summary_in_flight = None;
            self.pause_push();
            self.clipboard.interrupt();
            self.approvals.clear();
            self.approval_watches.clear();
            self.modal = self.modal.take().filter(|modal| {
                matches!(
                    modal,
                    Modal::NewWorkspace { .. } | Modal::ReplaceProfile { .. }
                )
            });
            if let Some(pane) = &mut self.pane
                && !pane.paused
            {
                pane.notice = pane.retirement_notice();
                pane.status = Some(pane.explain("Pane watching paused."));
                // Nothing unconfirmed is ever followed by silent new input.
                pane.resumes = pane.notice.is_none()
                    && self
                        .remotes
                        .iter()
                        .any(|remote| remote.id() == pane.remote && !remote.password_visit);
                pane.paused = true;
                pane.running = false;
                pane.input = InputState::Off;
                pane.pending = 0;
                pane.submitting = None;
                pane.generation = 0;
            }
            if let Some(chat) = &mut self.chat {
                chat.pause();
            }
            let passwords: Vec<_> = self
                .remotes
                .iter()
                .filter(|remote| remote.password_visit)
                .map(|remote| remote.id().to_owned())
                .collect();
            for id in passwords {
                self.disconnect(&id);
            }
            for visit in &mut self.visits {
                visit.invalidate();
            }
            for remote in &mut self.remotes {
                if remote.conn == Conn::Off {
                    continue;
                }
                remote.generation = 0;
                remote.refreshing_sessions = false;
                remote.mark_summaries_stale();
                if matches!(&remote.conn, Conn::Failed(fault) if matches!(fault.kind, FaultKind::SessionList | FaultKind::Authority))
                {
                    continue;
                }
                remote.retire_endpoint();
            }
            self.send(Command::StopAll);
            return;
        }
        self.returning = match self.page {
            Page::Workspaces | Page::Chat => true,
            Page::Pane => self.pane.as_ref().is_some_and(|pane| pane.resumes),
            _ => false,
        };
        let refused = self.presented_attachment()
            .and_then(|id| self.remote(id))
            .filter(|remote| matches!(&remote.conn, Conn::Failed(fault) if fault.kind == FaultKind::SessionList))
            .map(|remote| remote.id().to_owned());
        if let Some(remote) = refused {
            self.show_failure(&remote);
        }
        self.reconcile();
        self.push_changed();
        self.advance_alert();
    }

    /// Continue the presented page on `remote`, which just connected after the app came back.
    fn return_to_page(&mut self, remote: &str) {
        if !self.returning || !self.presents(remote) {
            return;
        }
        self.returning = false;
        match self.page {
            Page::Workspaces => self.refresh_visit(),
            Page::Chat => self.with_chat(|chat, generation| chat.resume(generation)),
            Page::Pane => self.resume_pane(),
            _ => {}
        }
    }

    fn reconcile_listed_visits(&mut self, remote: &str) {
        let shortcut = self.chat.as_ref().filter(|chat| {
            self.page == Page::Chat && self.chat_from_home && chat.place.remote == remote
        });
        let presented_session = if let Some(chat) = shortcut {
            Some(chat.place.session.session_id.clone())
        } else if self.presents(remote) {
            self.visit().map(|visit| visit.session.session_id.clone())
        } else {
            None
        };
        let sessions = self
            .remotes
            .iter()
            .find(|entry| entry.id() == remote)
            .and_then(|entry| entry.sessions.as_deref())
            .unwrap_or_default();
        let selected = |id: &str| {
            sessions
                .iter()
                .find(|entry| entry.running && entry.session_id == id)
        };
        let mut changed_runtime = shortcut.is_some_and(|chat| {
            selected(&chat.place.session.session_id).is_some_and(|session| {
                session.daemon_id.as_deref() != Some(chat.place.session.daemon_id.as_str())
            })
        });
        self.visits.retain_mut(|visit| {
            if visit.remote != remote {
                return true;
            }
            let Some(session) = selected(&visit.session.session_id) else {
                return false;
            };
            if session.daemon_id != visit.session.daemon_id {
                changed_runtime |=
                    shortcut.is_none() && presented_session.as_ref() == Some(&session.session_id);
                *visit = Visit::new(remote, session.clone());
            } else if visit.session != *session {
                visit.session = session.clone();
            }
            true
        });
        if let Some(id) = presented_session {
            if selected(&id).is_none() {
                self.go_home();
                self.session_refused(remote, &id, SESSION_GONE.into());
            } else if changed_runtime && shortcut.is_some() {
                self.go_home();
            } else if changed_runtime {
                self.leave_page();
                if !matches!(self.modal, Some(Modal::NewAgent { .. })) {
                    self.modal = None;
                }
                self.show_overview();
            }
        }
    }

    /// Retire pending Home results of a remote whose catalog was read by another path.
    pub(crate) fn supersede_summary(&mut self, remote: &str) {
        if self
            .summary_in_flight
            .as_ref()
            .is_some_and(|(id, _, _)| id == remote)
        {
            self.summary_in_flight = None;
        }
    }

    // ---- events ---------------------------------------------------------------------------

    /// Apply a host or platform result and advance an activation waiting on it.
    pub fn apply(&mut self, event: Event) {
        self.apply_event(event);
        self.advance_alert();
        self.reconcile_agent_picker();
    }

    fn apply_event(&mut self, event: Event) {
        match event {
            Event::Key(result) => {
                self.key_busy = false;
                self.confirm_forget = false;
                self.key_absence_unconfirmed =
                    matches!(&result, Err(KeyError::UnconfirmedAbsence(_)));
                let (previous, paired) = (self.credential(), self.push_targets());
                self.key = match result {
                    Ok(key) => {
                        self.message = key.is_none().then(|| (KEY_NEEDED.into(), false));
                        Load::Ready(key)
                    }
                    Err(KeyError::UnconfirmedAbsence(error) | KeyError::Unavailable(error)) => {
                        Load::Failed(format!("Device key unavailable: {error}"))
                    }
                };
                if previous != self.credential() {
                    self.push_identity_changed(paired.unwrap_or_default());
                    if previous.is_some() {
                        let ids: Vec<_> = self
                            .remotes
                            .iter()
                            .map(|remote| remote.id().to_owned())
                            .collect();
                        for id in ids {
                            self.disconnect(&id);
                            let remote = self.remote_mut(&id).expect("listed remote");
                            remote.enabled = false;
                            remote.picks.clear();
                        }
                        self.reconcile_approvals();
                    }
                }
                if self.hosts_loaded {
                    let hosts = self
                        .remotes
                        .iter()
                        .map(|remote| remote.host.clone())
                        .collect();
                    self.set_hosts(hosts);
                }
            }
            Event::KeyCreatable(creatable) => self.can_create_key = creatable,
            Event::WidgetPrograms(support) => self.widget_support = support,
            Event::AppearanceSaved(result) => {
                self.appearance_status = result
                    .err()
                    .map(|error| format!("Could not save appearance: {error}"))
                    .unwrap_or_default();
            }
            Event::KeyForgotten(result) => {
                match result {
                    Ok(()) => {
                        let paired = self.push_targets();
                        self.push_identity_changed(paired.unwrap_or_default());
                        self.key = Load::Ready(None);
                        let remotes = self
                            .remotes
                            .iter()
                            .map(|remote| remote.id().to_owned())
                            .collect::<Vec<_>>();
                        for id in remotes {
                            self.disconnect(&id);
                            let remote = self.remote_mut(&id).expect("listed remote");
                            remote.enabled = false;
                            remote.picks.clear();
                        }
                        self.visits.clear();
                        self.unchecked.clear();
                        self.summary_in_flight = None;
                        self.reconcile_approvals();
                        self.message = Some((KEY_NEEDED.into(), false));
                    }
                    Err(error) => self.message = Some((error, true)),
                }
                self.send(Command::LoadSetup);
            }
            Event::Hosts { hosts, writable } => {
                self.can_save = writable;
                self.hosts_loaded = true;
                match hosts {
                    Ok(hosts) => self.set_hosts(hosts),
                    Err(error) => self.message = Some((format!("Host settings: {error}"), true)),
                }
            }
            Event::Stored { generation, result } => {
                let was_editing = self.saving_profile() && self.editor.receipt == generation;
                if was_editing {
                    self.editor.saving = false;
                }
                match result {
                    Ok(_) if was_editing => {
                        self.editor = Editor::default();
                        self.page = Page::Manage;
                        self.message = Some(("Remote saved. Connect when ready.".into(), false));
                    }
                    Ok(_) => {}
                    Err(error) if was_editing => {
                        self.editor.error = Some(format!("Host settings: {error}"))
                    }
                    Err(error) => self.message = Some((format!("Host settings: {error}"), true)),
                }
            }
            Event::Probed {
                remote,
                generation,
                result,
            } => {
                let occupied = self.modal.is_some();
                let Some(entry) = self
                    .remote_mut(&remote)
                    .filter(|entry| entry.generation == generation)
                else {
                    return;
                };
                match result {
                    // Another question, such as a password being typed, keeps the screen.
                    Ok(_) if occupied => {
                        entry.conn = Conn::Failed(Fault::other(HOST_KEY_UNSEEN));
                    }
                    Ok(key) => {
                        entry.conn = Conn::Off;
                        if self.page == Page::Manage {
                            self.modal = Some(Modal::Verify {
                                remote,
                                key,
                                form: Occurrence::fresh(),
                            });
                        }
                    }
                    Err(error) => entry.conn = Conn::Failed(Fault::other(error)),
                }
            }
            Event::Discovery {
                remote,
                generation,
                status,
            } => {
                let Some(entry) = self.remote_mut(&remote).filter(|entry| {
                    entry.generation == generation
                        && matches!(entry.conn, Conn::Connecting(_) | Conn::Retrying(_))
                }) else {
                    return;
                };
                match status {
                    Discovery::Connecting(message) => entry.conn = Conn::Connecting(message),
                    Discovery::Retrying(message) => entry.conn = Conn::Retrying(message),
                    Discovery::Connected(sessions) => {
                        entry.conn = Conn::Connected;
                        entry.connection = generation;
                        entry.replace_sessions(sessions);
                        self.reconcile_chat_sessions(&remote);
                        self.reconcile_listed_visits(&remote);
                        self.return_to_page(&remote);
                        self.refresh_approvals(&remote);
                        self.pump();
                    }
                    Discovery::Failed(fault) => {
                        let asks = !entry.password_attempt;
                        let invalid =
                            matches!(fault.kind, FaultKind::Authority | FaultKind::Password);
                        entry.conn = Conn::Failed(fault);
                        if self.presents(&remote) && (invalid || self.page != Page::Workspaces) {
                            self.show_failure(&remote);
                        }
                        if invalid {
                            self.forget_remote_data(&remote);
                        }
                        if asks {
                            self.prompt_password(&remote);
                        }
                    }
                }
            }
            Event::Sessions {
                remote,
                generation,
                result,
            } => {
                let Some(entry) = self
                    .remote_mut(&remote)
                    .filter(|entry| entry.generation == generation && entry.refreshing_sessions)
                else {
                    return;
                };
                entry.refreshing_sessions = false;
                match result {
                    Ok(sessions) => {
                        let superseded =
                            self.summary_in_flight
                                .as_ref()
                                .is_some_and(|(id, session, _)| {
                                    id == &remote
                                        && self.remote(id).and_then(|entry| {
                                            entry
                                                .sessions
                                                .iter()
                                                .flatten()
                                                .find(|listed| &listed.session_id == session)
                                        }) != sessions
                                            .iter()
                                            .find(|listed| &listed.session_id == session)
                                });
                        self.remote_mut(&remote)
                            .expect("listed remote")
                            .replace_sessions(sessions);
                        if superseded {
                            self.supersede_summary(&remote);
                        }
                        self.reconcile_chat_sessions(&remote);
                        self.reconcile_listed_visits(&remote);
                        self.refresh_approvals(&remote);
                        self.pump();
                    }
                    Err(fault) if fault.kind == FaultKind::SessionList => {
                        entry.session_refresh_error = Some(fault.message);
                    }
                    Err(fault) if !self.metadata_failure_is_local(&remote, &fault.kind) => {
                        let message = format!("Could not refresh sessions: {}", fault.message);
                        self.host_failed(&remote, message, fault.kind, true);
                    }
                    Err(_) => {}
                }
            }
            Event::Summary {
                remote,
                generation,
                session_id,
                result,
            } => {
                if !self
                    .summary_in_flight
                    .as_ref()
                    .is_some_and(|(id, session, current)| {
                        id == &remote && session == &session_id && *current == generation
                    })
                {
                    return;
                }
                self.summary_in_flight = None;
                match result {
                    Err(fault)
                        if matches!(fault.kind, FaultKind::Authority | FaultKind::Password) =>
                    {
                        let message = format!("Could not read workspaces: {}", fault.message);
                        self.host_failed(&remote, message, fault.kind, true);
                    }
                    result => {
                        let Some(entry) = self.remote_mut(&remote) else {
                            return;
                        };
                        entry.stale.remove(&session_id);
                        match result {
                            Ok(catalog) => {
                                let summary = Summary::Ready {
                                    connection: entry.connection,
                                    session: catalog.session,
                                    workspaces: catalog
                                        .workspaces
                                        .into_iter()
                                        .map(|workspace| {
                                            (
                                                workspace.workspace_id,
                                                workspace.workspace_name,
                                                workspace.panes.len(),
                                            )
                                        })
                                        .collect(),
                                };
                                entry.summaries.insert(session_id, summary);
                            }
                            Err(fault) if fault.kind == FaultKind::Refused => {
                                entry
                                    .summaries
                                    .insert(session_id, Summary::Unavailable(fault.message));
                            }
                            Err(_) => {
                                entry
                                    .summaries
                                    .entry(session_id)
                                    .or_insert_with(|| Summary::Unavailable(String::new()));
                            }
                        }
                    }
                }
                self.pump();
            }
            Event::Catalog { generation, result } => {
                let Some(position) = self
                    .visits
                    .iter()
                    .position(|visit| visit.refreshing && visit.generation == generation)
                else {
                    return;
                };
                let presented = position == 0 && self.page == Page::Workspaces;
                let local_failure = result.as_ref().is_err_and(|fault| {
                    self.metadata_failure_is_local(&self.visits[position].remote, &fault.kind)
                });
                let visit = &mut self.visits[position];
                visit.supersede_read(None);
                match result {
                    Ok(catalog) => {
                        let expanded = visit.expanded.len();
                        if let Creation::Unknown(_) = visit.creation {
                            visit.creation = Creation::Idle;
                        }
                        let remote = visit.remote.clone();
                        if visit.show_catalog(catalog) {
                            visit.retire_usage();
                        }
                        visit.status = (visit.expanded.len() < expanded)
                            .then(|| "That workspace is no longer available.".into());
                        let catalog = visit.catalog.as_ref().expect("verified catalog");
                        self.unchecked.retain(|pane| !pane.ended(&remote, catalog));
                        if presented {
                            self.reconcile_chat_workspaces(&remote);
                            self.start_usage();
                        }
                    }
                    Err(fault) if local_failure => {
                        visit.status = Some(fault.message);
                    }
                    Err(fault) => {
                        let remote = visit.remote.clone();
                        if fault.kind == FaultKind::Refused {
                            let session = visit.session.session_id.clone();
                            if presented {
                                self.go_home();
                            }
                            self.session_refused(&remote, &session, fault.message);
                        } else {
                            // Failure after discovery must not loop discovery and inspection.
                            let retry = visit.verified;
                            let message = format!("Could not read workspaces: {}", fault.message);
                            self.host_failed(&remote, message, fault.kind, retry);
                        }
                    }
                }
            }
            Event::ManagedHarnesses { generation, result } => {
                self.finish_agent_catalog(generation, result);
            }
            Event::Created {
                generation,
                outcome,
            } => self.finish_creation(generation, outcome),
            Event::Usage { generation, result } => {
                let now = crate::chat::now_ms();
                let thresholds = self.thresholds;
                let Some(visit) = self
                    .visits
                    .front_mut()
                    .filter(|visit| visit.usage.generation == generation && generation != 0)
                else {
                    return;
                };
                match result {
                    Ok(view) => {
                        visit.usage.replace(
                            usage_projection(&view, now, &thresholds),
                            usage_tiles(&view),
                        );
                        visit.usage.current = true;
                        visit.usage.error = None;
                    }
                    Err(error) => {
                        visit.retire_usage();
                        visit.usage.error = Some(error);
                    }
                }
            }
            Event::Scene(generation, scene) => {
                let Some(pane) = self.pane_for(generation) else {
                    return;
                };
                match pane.terminal.apply(scene.revision, scene.scene) {
                    Ok(()) => {
                        if pane.status.as_deref() == Some("Opening pane…") {
                            pane.status = None;
                        }
                        let _ = scene.projected.send(());
                    }
                    Err(error) => {
                        pane.status = Some(pane.explain(format!("Pane watch ended: {error}")));
                        pane.notice = None;
                    }
                }
            }
            Event::Running(generation, running) => {
                let Some(pane) = self.pane_for(generation) else {
                    return;
                };
                pane.running = running;
                if !running && pane.input != InputState::Blocked && !pane.refused() {
                    pane.input = InputState::Off;
                }
                let owner = PaneIdentity::of(pane);
                self.last_watch = Some((generation, owner));
                self.maybe_enable();
            }
            Event::PaneEnded(generation, result) => {
                let Some(pane) = self.pane_for(generation) else {
                    return;
                };
                let remote = pane.remote.clone();
                let message = match result {
                    Ok(()) => pane.explain("Pane closed."),
                    Err(fault) if matches!(fault.kind, FaultKind::Refused | FaultKind::Offline) => {
                        pane.explain(fault.message)
                    }
                    Err(fault) => {
                        let message = format!("Pane watch ended: {}", fault.message);
                        self.host_failed(&remote, message, fault.kind, true);
                        return;
                    }
                };
                self.pane = None;
                self.clipboard.interrupt();
                if self.page == Page::Pane {
                    self.show_overview();
                }
                if let Some(visit) = self.visits.front_mut() {
                    visit.status = Some(message);
                }
            }
            Event::Input(generation, outcome, submit) => {
                // The line is settled even if its pane was left or reopened.
                self.settle_submit(submit, outcome.into());
                self.input_outcome(generation, outcome, submit.is_some());
            }
            Event::InputRefused(generation, error, submit) => {
                self.settle_submit(submit, SubmitFate::NotSent);
                if error == PaneInputSubmitError::Full {
                    self.hold_input(generation);
                }
                let Some(pane) = self.pane_for(generation) else {
                    return;
                };
                if pane.input == InputState::Enabling {
                    pane.input = InputState::Blocked;
                } else {
                    pane.pending = pane.pending.saturating_sub(1);
                }
                if error == PaneInputSubmitError::Closed {
                    pane.input = InputState::Blocked;
                }
                pane.warn(match error {
                    PaneInputSubmitError::Full => INPUT_FULL,
                    PaneInputSubmitError::Closed => {
                        "Input connection closed. This input was not sent."
                    }
                    PaneInputSubmitError::NotReady => INPUT_NOT_READY,
                    PaneInputSubmitError::InvalidText => "This text could not be sent to the pane.",
                });
            }
            Event::Approvals {
                remote,
                session_id,
                generation,
                approvals,
            } => {
                let Some(watch) = self.approval_watch(&remote, &session_id, generation) else {
                    return;
                };
                watch.reported_error = None;
                let context = self.remote(&remote).map_or_else(String::new, |entry| {
                    format!(
                        "{} › {}",
                        entry.host.label(),
                        entry.session_name(&session_id)
                    )
                });
                self.approvals.retain(|approval| {
                    approval.remote != remote || approval.session_id != session_id
                });
                self.approvals
                    .extend(approvals.into_iter().map(|approval| Approval {
                        context: format!("{context} › {}", approval.workspace_name),
                        remote: remote.clone(),
                        session_id: session_id.clone(),
                        approval,
                    }));
            }
            Event::ApprovalsEnded {
                remote,
                session_id,
                generation,
                error,
            } => {
                let Some(watch) = self.approval_watch(&remote, &session_id, generation) else {
                    return;
                };
                watch.ended = true;
                let error = error.filter(|error| watch.reported_error.as_ref() != Some(error));
                self.approvals.retain(|approval| {
                    approval.remote != remote || approval.session_id != session_id
                });
                if let Some(error) = error
                    && let Some(entry) = self.remote(&remote)
                {
                    let notice = format!(
                        "{} · {}: backend confirmations unavailable: {error}",
                        entry.host.address(),
                        entry.session_name(&session_id),
                    );
                    self.approval_watch(&remote, &session_id, generation)
                        .expect("current watch")
                        .reported_error = Some(error);
                    self.decision_notice = Some(notice.into());
                }
            }
            Event::Decided(result) => {
                self.deciding = None;
                self.decision = None;
                if let Err(error) = result {
                    let notice = format!(
                        "Coordinator decision unconfirmed: {error}. Reconnect to check the current role before retrying."
                    );
                    self.decision_notice = Some(notice.into());
                }
            }
            Event::ClipboardRequested(generation, pending) => {
                self.clipboard.requested(generation, pending);
            }
            Event::ClipboardAnswered(generation, answer) => {
                self.clipboard.finished(generation, answer);
            }
            Event::DownloadFolder(folder) => {
                self.downloads.get_or_insert_default().folder = folder;
            }
            Event::Push(completion) => self.push_finished(completion),
            Event::PushChanged => self.push_changed(),
            Event::NotificationTapped(tap) => self.open_tap(tap),
            Event::AlertVerified(id, result) => self.alert_verified(id, result),
            Event::HardwareKeyboard(present) => self.hardware_keyboard = present,
            Event::PairingDue { host, generation } => self.pairing_due(&host, generation),
            Event::Uploaded {
                at,
                request,
                result,
            } => {
                if let Some(chat) = self.chat_of(&at.remote) {
                    chat.uploaded(&at, request, result);
                }
                self.settle_chat(&at.remote);
            }
            Event::Posted {
                remote,
                request,
                outcome,
            } => {
                if let Some(chat) = self.chat_of(&remote) {
                    chat.posted(request, outcome);
                }
                self.settle_chat(&remote);
            }
            Event::QuestionResolved {
                remote,
                request,
                outcome,
            } => {
                if let Some(chat) = self.chat_of(&remote) {
                    let commands = chat.resolved(request, outcome);
                    self.out.extend(commands);
                }
                self.settle_chat(&remote);
            }
            Event::QuestionChecked {
                remote,
                request,
                result,
            } => {
                if let Some(chat) = self.chat_of(&remote) {
                    chat.checked(request, result);
                }
                self.settle_chat(&remote);
            }
            mut event => {
                self.admit_image(&mut event);
                let generation = self.next();
                let Some(chat) = &mut self.chat else {
                    return;
                };
                let commands = chat.apply(generation, event);
                let remote = chat.place.remote.clone();
                self.out.extend(commands);
                self.settle_chat(&remote);
            }
        }
    }

    /// Fit a loaded image into the memory that the chats of every remote share, or turn it into
    /// the failure the reader sees.
    fn admit_image(&mut self, event: &mut Event) {
        let Event::Image(key, attempt, result) = event else {
            return;
        };
        let Ok(Some(raster)) = result else {
            return;
        };
        let Some(chat) = &mut self.chat else {
            return;
        };
        if !chat.reader.images.is_live_attempt(key, *attempt) {
            return;
        }
        let parked = &mut self.parked;
        let room = make_room(
            |visit| {
                visit(&mut chat.reader.images);
                for chat in parked.values_mut() {
                    visit(&mut chat.reader.images);
                }
            },
            raster.bytes,
        );
        if !room {
            *result = Err(LoadError::memory_full());
        }
    }

    /// Present a fresh transient notice, even if its words repeat the last one.
    pub(crate) fn show_toast(&mut self, message: impl Into<String>) {
        self.toast = Some((Occurrence::fresh(), message.into()));
    }

    /// The current notice and its exact presentation identity.
    pub(crate) fn toast(&self) -> Option<(Occurrence, &str)> {
        self.toast
            .as_ref()
            .map(|(occurrence, message)| (*occurrence, message.as_str()))
    }

    /// Dismiss only the notice identified by `occurrence`.
    pub(crate) fn dismiss_toast(&mut self, occurrence: Occurrence) {
        if self.toast().is_some_and(|(shown, _)| shown == occurrence) {
            self.toast = None;
        }
    }

    /// Show a chat's notice and retire its remote when the chat found its authority changed.
    fn settle_chat(&mut self, remote: &str) {
        let Some(chat) = self.chat_of(remote) else {
            return;
        };
        let toast = chat.toast.take();
        let lost = std::mem::take(&mut chat.authority_lost);
        if let Some(toast) = toast {
            self.show_toast(toast);
        }
        if lost {
            let message = "Authority changed; review this remote before reconnecting";
            self.host_failed(remote, message.into(), FaultKind::Authority, false);
        }
    }

    fn metadata_failure_is_local(&self, remote: &str, kind: &FaultKind) -> bool {
        *kind == FaultKind::Offline
            || (*kind == FaultKind::Other && self.presented_attachment() == Some(remote))
    }

    /// The pane or chat route currently on screen, whether live or paused.
    fn presented_attachment(&self) -> Option<&str> {
        match self.page {
            Page::Pane => self.pane.as_ref().map(|pane| pane.remote.as_str()),
            Page::Chat => self.chat.as_ref().map(|chat| chat.place.remote.as_str()),
            _ => None,
        }
    }

    /// Whether the page on screen shows something of `remote`.
    fn presents(&self, remote: &str) -> bool {
        let presented = if self.page == Page::Workspaces {
            self.visit().map(|visit| visit.remote.as_str())
        } else {
            self.presented_attachment()
        };
        presented == Some(remote)
    }

    /// Leave the page on screen for Manage, where the remote's card says why it did not connect
    /// and offers to retry. Its visits, chat and drafts stay.
    fn show_failure(&mut self, remote: &str) {
        let (input, post) = self.unconfirmed(remote);
        self.leave_page();
        self.modal = None;
        self.returning = false;
        self.page = Page::Manage;
        self.message = None;
        self.report_failure(String::new(), input, post);
    }

    /// What was sent through `remote` without an answer, which connecting again does not settle:
    /// its pane's input notice, and whether a post is unconfirmed.
    fn unconfirmed(&mut self, remote: &str) -> (Option<&'static str>, bool) {
        let input = (self.pane.as_ref())
            .filter(|pane| pane.remote == remote)
            .and_then(PaneView::retirement_notice);
        let post = (self.chat_of(remote)).is_some_and(|chat| chat.composer.delivery_uncertain());
        (input, post)
    }

    /// Show `message` and what is unconfirmed on Manage, or keep its message if there is neither.
    fn report_failure(&mut self, mut message: String, input: Option<&str>, post: bool) {
        for warning in input.into_iter().chain(post.then_some(POST_UNKNOWN)) {
            if !message.is_empty() {
                message.push('\n');
            }
            message.push_str(warning);
        }
        if !message.is_empty() {
            self.message = Some((message, true));
        }
    }

    /// What the overview says about `visit`: how its remote connects, until that is done.
    pub fn overview_status<'a>(&'a self, visit: &'a Visit) -> Option<&'a str> {
        match self.remote(&visit.remote).map(|remote| &remote.conn) {
            Some(Conn::Connecting(status) | Conn::Retrying(status)) => Some(status),
            _ => visit.status.as_deref(),
        }
    }

    /// Retire the dead endpoint. Only same-scope metadata and drafts may survive a transport loss.
    fn host_failed(&mut self, id: &str, mut message: String, kind: FaultKind, retry: bool) {
        let terminal = matches!(kind, FaultKind::Authority | FaultKind::Password);
        let shown = self.presents(id);
        let (input, post) = self.unconfirmed(id);
        if post && !shown {
            self.show_toast("Post unconfirmed. Check history.");
        }
        let forget = terminal || self.remote(id).is_some_and(|remote| remote.password_visit);
        if forget {
            self.forget_remote_data(id);
        } else if let Some(chat) = self.chat_of(id) {
            chat.leave();
        }
        self.close_connection(id);
        if self.pane.take_if(|pane| pane.remote == id).is_some() {
            self.clipboard.interrupt();
        }
        if (terminal || !retry)
            && let Some(entry) = self.remote_mut(id)
        {
            entry.conn = Conn::Failed(Fault {
                message: if terminal {
                    std::mem::take(&mut message)
                } else {
                    message.clone()
                },
                kind: kind.clone(),
            });
        }
        if shown {
            self.send(Command::StopUsage);
            self.modal = None;
            if !forget && self.page == Page::Workspaces {
                self.returning = true;
                if let Some(visit) = self.visit_mut() {
                    visit.status = Some(message.clone());
                }
            } else {
                self.returning = false;
                self.page = Page::Manage;
                self.message = None;
            }
        }
        if self.page == Page::Manage {
            self.report_failure(message, input, post);
        }
        if terminal {
            self.alert_host_invalid(id);
        }
        self.reconcile();
        if kind == FaultKind::Password {
            self.prompt_password(id);
        }
    }

    /// A session refused to open: forget its visit and show why on its Home card, or above the
    /// cards if it has none, as after an alert of a remote that is switched off.
    fn session_refused(&mut self, id: &str, session: &str, message: String) {
        if self
            .summary_in_flight
            .as_ref()
            .is_some_and(|(remote, pending, _)| remote == id && pending == session)
        {
            self.summary_in_flight = None;
        }
        self.visits
            .retain(|visit| visit.remote != id || visit.session.session_id != session);
        let Some(entry) = self
            .remote_mut(id)
            .filter(|entry| (entry.shown().iter()).any(|attached| attached.session_id == session))
        else {
            self.push.notice = message;
            self.pump();
            return;
        };
        entry.stale.remove(session);
        entry
            .summaries
            .insert(session.to_owned(), Summary::Unavailable(message));
        self.pump();
    }

    fn input_outcome(&mut self, generation: u64, outcome: PaneInputOutcome, submitted: bool) {
        let Some(pane) = self.pane_for(generation) else {
            return;
        };
        if pane.input == InputState::Enabling {
            pane.status = None;
            pane.input = if outcome == PaneInputOutcome::Enabled {
                InputState::Enabled
            } else {
                pane.warn(if outcome == PaneInputOutcome::Unknown {
                    "Could not confirm the input grant."
                } else {
                    "The pane did not grant input."
                });
                InputState::Blocked
            };
            return;
        }
        if matches!(
            outcome,
            PaneInputOutcome::Disabled | PaneInputOutcome::Enabled
        ) {
            return;
        }
        pane.pending = pane.pending.saturating_sub(1);
        match outcome {
            PaneInputOutcome::Rejected
            | PaneInputOutcome::Unknown
            | PaneInputOutcome::EnterUnknown
            | PaneInputOutcome::TextOnly { grant_lost: true } => pane.input = InputState::Blocked,
            _ => {}
        }
        match outcome {
            PaneInputOutcome::Accepted if submitted && pane.notice == Some(SUBMIT_PENDING) => {
                pane.notice = None;
            }
            PaneInputOutcome::NoBytes => pane.warn("This key produced no terminal input."),
            PaneInputOutcome::TextOnly { .. } => pane.warn("Text was queued; Enter was not sent."),
            PaneInputOutcome::EnterUnknown => pane.notice = Some(ENTER_UNKNOWN),
            PaneInputOutcome::Rejected => {
                pane.warn("Input was rejected. Unsent keys were discarded.");
            }
            PaneInputOutcome::Unknown => pane.notice = Some(INPUT_UNKNOWN),
            PaneInputOutcome::Canceled => {
                pane.notice.get_or_insert("Unsent input was discarded.");
            }
            _ => {}
        }
        self.maybe_enable();
    }

    fn pane_for(&mut self, generation: u64) -> Option<&mut PaneView> {
        self.pane
            .as_mut()
            .filter(|pane| pane.generation == generation && generation != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_foreground_transport::SavedProfile;
    use bkpr_mobile_core::chat_draft::Selection;

    fn key() -> DeviceKey {
        DeviceKey {
            fingerprint: "SHA256:JjpNvkFIj7hyFLADIznbufDI2hTBbfzxMIS/PCVS7KU".into(),
            public_line: None,
        }
    }

    #[test]
    fn ambiguous_key_lookup_requires_current_delete_confirmation() {
        let mut model = Model::new();
        model.apply(Event::KeyCreatable(true));
        model.apply(Event::Key(Err(KeyError::UnconfirmedAbsence(
            "preserved".into(),
        ))));
        assert!(model.can_forget_key());
        model.forget_key();
        assert!(model.take_commands().is_empty());

        model.toggle_forget(true);
        model.toggle_forget(false);
        model.forget_key();
        assert!(model.take_commands().is_empty());

        model.toggle_forget(true);
        model.manage_key();
        assert!(matches!(
            model.take_commands().as_slice(),
            [Command::LoadSetup]
        ));
        model.apply(Event::Key(Err(KeyError::UnconfirmedAbsence(
            "preserved".into(),
        ))));
        model.forget_key();
        assert!(model.take_commands().is_empty());

        model.toggle_forget(true);
        model.forget_key();
        assert!(matches!(
            model.take_commands().as_slice(),
            [Command::ForgetKey]
        ));

        model.apply(Event::KeyForgotten(Err("deletion failed".into())));
        assert!(matches!(
            model.take_commands().as_slice(),
            [Command::LoadSetup]
        ));
        model.apply(Event::Key(Err(KeyError::Unavailable(
            "service failed".into(),
        ))));
        model.toggle_forget(true);
        model.forget_key();
        assert!(model.take_commands().is_empty());
    }

    const PIN: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";

    fn fixed() -> HostEntry {
        HostEntry::fixed(HostProfile::new("tower.example.org", "me", "", PIN).unwrap())
    }

    fn session(id: &str) -> SessionEntry {
        SessionEntry {
            name: id.into(),
            session_id: id.into(),
            running: true,
            daemon_id: Some("daemon".into()),
        }
    }

    fn ready() -> Model {
        let mut model = Model::new();
        model.apply(Event::Key(Ok(Some(key()))));
        model.apply(Event::Hosts {
            hosts: Ok(vec![fixed()]),
            writable: false,
        });
        model.take_commands();
        model
    }

    /// The queued connection attempt.
    fn connecting(model: &mut Model) -> (u64, Cancellation) {
        model
            .take_commands()
            .into_iter()
            .find_map(|command| match command {
                Command::Connect {
                    generation, cancel, ..
                } => Some((generation, cancel)),
                _ => None,
            })
            .expect("connect")
    }

    fn connected(model: &mut Model) {
        model.toggle_connection("cli", true);
        discovered(model);
    }

    /// Why `remote` is not connected, as its card on Manage says it.
    fn failure<'a>(model: &'a Model, remote: &str) -> &'a str {
        match &model.remote(remote).unwrap().conn {
            Conn::Failed(fault) => &fault.message,
            other => panic!("expected a failed connection, got {other:?}"),
        }
    }

    /// Finish the queued connection attempt.
    fn discovered(model: &mut Model) {
        let (generation, _) = connecting(model);
        model.apply(Event::Discovery {
            remote: "cli".into(),
            generation,
            status: Discovery::Connected(vec![session("s1"), session("s2")]),
        });
    }

    #[test]
    fn switching_a_remote_on_connects_and_attached_sessions_reach_home() {
        let mut model = ready();
        connected(&mut model);
        assert!(model.remote("cli").unwrap().connected());
        assert!(model.remote("cli").unwrap().shown().is_empty());
        model.take_commands();
        model.toggle_session("cli", "s2", true);
        let shown: Vec<_> = model.remote("cli").unwrap().shown();
        assert_eq!(shown.len(), 1);
        let commands = model.take_commands();
        assert!(
            commands
                .iter()
                .any(|command| matches!(command, Command::WatchApprovals { .. }))
        );
    }

    /// The queued approval watch, which follows the end of the one it replaces.
    fn watched_approvals(model: &mut Model) -> Option<u64> {
        let commands = model.take_commands();
        let position = |wanted: fn(&Command) -> bool| commands.iter().position(wanted);
        let stopped = position(|command| matches!(command, Command::StopApprovals { .. }));
        let watched = position(|command| matches!(command, Command::WatchApprovals { .. }));
        assert!(watched.is_none() || stopped < watched);
        commands.iter().find_map(|command| match command {
            Command::WatchApprovals { generation, .. } => Some(*generation),
            _ => None,
        })
    }

    fn list_for_approvals(model: &mut Model, session_id: &str, daemon: &str) -> Option<u64> {
        model.go_home();
        model.open_manage();
        let generation = model.remote("cli").unwrap().generation;
        model.apply(Event::Sessions {
            remote: "cli".into(),
            generation,
            result: Ok(vec![SessionEntry {
                daemon_id: Some(daemon.into()),
                ..session(session_id)
            }]),
        });
        watched_approvals(model)
    }

    #[test]
    fn a_session_list_restarts_only_approval_watches_that_ended() {
        let mut model = ready();
        connected(&mut model);
        model.toggle_session("cli", "s1", true);
        let mut watch = watched_approvals(&mut model).expect("watch");
        let ended = |generation| Event::ApprovalsEnded {
            remote: "cli".into(),
            session_id: "s1".into(),
            generation,
            error: None,
        };
        assert_eq!(list_for_approvals(&mut model, "s1", "daemon"), None);
        // The daemon restarted, whether or not the watch already noticed.
        for (daemon, noticed) in [("daemon", true), ("second", false), ("third", true)] {
            if noticed {
                model.apply(ended(watch));
            }
            let next = list_for_approvals(&mut model, "s1", daemon).expect("another watch");
            model.apply(ended(watch));
            assert_eq!(
                list_for_approvals(&mut model, "s1", daemon),
                None,
                "a late end of the old one"
            );
            watch = next;
        }
    }

    #[test]
    fn approval_errors_do_not_repeat_on_refresh_unless_something_changed() {
        let mut model = ready();
        connected(&mut model);
        model.toggle_session("cli", "s2", true);
        let first = watched_approvals(&mut model).expect("watch");
        let ended = |generation, session: &str, error: Option<&str>| Event::ApprovalsEnded {
            remote: "cli".into(),
            session_id: session.into(),
            generation,
            error: error.map(str::to_owned),
        };
        model.apply(ended(first, "s1", Some("late")));
        assert!(model.prompt().is_none());
        model.apply(ended(first, "s2", None));
        assert!(model.prompt().is_none());

        for (daemon, recovered, error, shown) in [
            ("daemon", false, "early eof", true),
            ("daemon", false, "early eof", false),
            ("daemon", false, "permission denied", true),
            ("daemon", true, "permission denied", true),
            ("new-daemon", false, "permission denied", true),
        ] {
            let generation = list_for_approvals(&mut model, "s2", daemon).expect("watch restarted");
            if recovered {
                model.apply(Event::Approvals {
                    remote: "cli".into(),
                    session_id: "s2".into(),
                    generation,
                    approvals: Vec::new(),
                });
            }
            model.apply(ended(generation, "s2", Some(error)));
            if shown {
                assert_eq!(
                    model.prompt().expect("notice").message,
                    format!("tower.example.org · s2: backend confirmations unavailable: {error}")
                );
                model.answer_prompt(true);
            }
            assert!(model.prompt().is_none());
        }
    }

    #[test]
    fn late_discovery_from_an_older_connection_is_ignored() {
        let mut model = ready();
        connected(&mut model);
        model.toggle_connection("cli", false);
        model.apply(Event::Discovery {
            remote: "cli".into(),
            generation: 1,
            status: Discovery::Connected(vec![session("late")]),
        });
        assert_eq!(model.remote("cli").unwrap().conn, Conn::Off);
    }

    fn request_agent_choices(model: &mut Model, workspace: &str) -> (u64, Cancellation) {
        model.open_new_agent(workspace);
        let commands = model.take_commands();
        let [
            Command::ListManagedHarnesses {
                remote,
                generation,
                session,
                cancel,
            },
        ] = commands.as_slice()
        else {
            panic!("expected one host catalog request");
        };
        assert_eq!(remote, "cli");
        assert_eq!(Some(session), model.visit().unwrap().info());
        (*generation, cancel.clone())
    }

    fn agent_choices(model: &Model) -> &AgentChoices {
        let Some(Modal::NewAgent { picker, .. }) = &model.modal else {
            panic!("expected a managed agent picker");
        };
        &picker.choices
    }

    fn request_agent_launch(model: &mut Model) -> (u64, Cancellation) {
        let (generation, _) = request_agent_choices(model, "workspace-docs");
        model.apply(Event::ManagedHarnesses {
            generation,
            result: Ok(vec![HarnessKind::Claude]),
        });
        model.start_agent(HarnessKind::Claude);
        let commands = model.take_commands();
        let [
            Command::CreateAgent {
                generation,
                workspace,
                kind: HarnessKind::Claude,
                session,
                cancel,
                ..
            },
        ] = commands.as_slice()
        else {
            panic!("expected one exact managed launch");
        };
        assert_eq!(workspace, "workspace-docs");
        assert_eq!(Some(session), model.visit().unwrap().info());
        (*generation, cancel.clone())
    }

    fn accepted_agent() -> CreationOutcome {
        let mut catalog = crate::fixtures::catalog();
        catalog.revision += 1;
        let docs = &mut catalog.workspaces[1];
        let mut new_pane = docs.panes[0].clone();
        new_pane.pane_id = "pane-new-claude".into();
        new_pane.window_id = "window-new-claude".into();
        new_pane.harness = Some(HarnessKind::Claude);
        docs.panes.push(new_pane);
        CreationOutcome::Accepted {
            catalog,
            pane_id: "pane-new-claude".into(),
        }
    }

    #[test]
    fn managed_agent_catalog_is_scoped_to_its_picker_and_workspace() {
        let mut model = workspaces();
        let (abandoned, cancelled) = request_agent_choices(&mut model, "workspace-rune");
        assert!(model.back());
        assert!(cancelled.is_cancelled());
        let (shown, _) = request_agent_choices(&mut model, "workspace-docs");
        model.apply(Event::ManagedHarnesses {
            generation: abandoned,
            result: Err(Fault {
                kind: FaultKind::Authority,
                message: "old endpoint changed".into(),
            }),
        });
        assert!(
            matches!(agent_choices(&model), AgentChoices::Loading(read) if read.generation == shown)
        );
        model.apply(Event::ManagedHarnesses {
            generation: abandoned,
            result: Ok(vec![HarnessKind::Omp]),
        });
        model.start_agent(HarnessKind::Omp);
        assert!(model.take_commands().is_empty());

        model.apply(Event::ManagedHarnesses {
            generation: shown,
            result: Ok(vec![HarnessKind::Claude]),
        });
        model.start_agent(HarnessKind::Omp);
        assert!(model.take_commands().is_empty());

        model.refresh_visit();
        let generation = model.visit().unwrap().generation;
        let mut catalog = crate::fixtures::catalog();
        catalog
            .workspaces
            .retain(|workspace| workspace.workspace_id != "workspace-docs");
        model.apply(Event::Catalog {
            generation,
            result: Ok(catalog),
        });
        assert_eq!(
            agent_choices(&model),
            &AgentChoices::Failed(AGENT_TARGET_CHANGED.into())
        );
        model.take_commands();
        model.start_agent(HarnessKind::Claude);
        assert!(model.take_commands().is_empty());
    }

    #[test]
    fn managed_agent_catalog_cancels_immediately_on_picker_or_endpoint_retirement() {
        let retirements: [fn(&mut Model); 3] = [
            |model| model.open_session("cli", "s1", None),
            |model| model.set_foreground(false),
            |model| model.close_connection("cli"),
        ];
        for retire in retirements {
            let mut model = workspaces();
            let (_, cancel) = request_agent_choices(&mut model, "workspace-docs");
            assert!(!cancel.is_cancelled());
            retire(&mut model);
            assert!(cancel.is_cancelled());
        }
    }

    #[test]
    fn managed_agent_catalog_routes_typed_connection_and_session_failures() {
        for kind in [
            FaultKind::Refused,
            FaultKind::Authority,
            FaultKind::Password,
            FaultKind::Other,
        ] {
            let mut model = workspaces();
            let (generation, _) = request_agent_choices(&mut model, "workspace-docs");
            let message = "catalog unavailable";
            model.apply(Event::ManagedHarnesses {
                generation,
                result: Err(Fault {
                    kind: kind.clone(),
                    message: message.into(),
                }),
            });
            match kind {
                FaultKind::Refused => {
                    assert_eq!(model.page, Page::Home);
                    assert!(model.visit().is_none());
                    let remote = model.remote("cli").unwrap();
                    assert!(remote.connected());
                    assert!(
                        matches!(&remote.summaries["s1"], Summary::Unavailable(error) if error == message)
                    );
                }
                FaultKind::Authority | FaultKind::Password => {
                    assert_eq!(model.page, Page::Manage);
                    assert!(model.visit().is_none());
                    assert!(
                        matches!(&model.remote("cli").unwrap().conn, Conn::Failed(fault) if fault.kind == kind)
                    );
                    assert_eq!(
                        matches!(model.modal, Some(Modal::Password { .. })),
                        kind == FaultKind::Password
                    );
                }
                FaultKind::Other => {
                    assert_eq!(model.page, Page::Workspaces);
                    assert!(model.visit_ready());
                    assert_eq!(agent_choices(&model), &AgentChoices::Failed(message.into()));
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn managed_agent_opens_only_the_exact_receipt_without_redispatch() {
        let mut model = workspaces();
        let (generation, _) = request_agent_launch(&mut model);
        model.start_agent(HarnessKind::Claude);
        model.new_shell("workspace-docs");
        assert!(model.take_commands().is_empty());
        model.apply(Event::Created {
            generation,
            outcome: accepted_agent(),
        });
        assert!(model.open_confirmed_agent());
        assert!(model.modal.is_none());
        assert_eq!(model.page, Page::Pane);
        let commands = model.take_commands();
        assert!(commands.iter().any(|command| matches!(
            command,
            Command::WatchPane { pane_id, .. } if pane_id == "pane-new-claude"
        )));
        assert!(commands.iter().all(|command| !matches!(
            command,
            Command::WatchPane { pane_id, .. } if pane_id != "pane-new-claude"
        )));
        model.apply(Event::Created {
            generation,
            outcome: accepted_agent(),
        });
        assert!(model.take_commands().is_empty());
    }

    #[test]
    fn managed_agent_receipt_does_not_open_a_pane_after_back_or_background() {
        for background in [false, true] {
            let mut model = workspaces();
            let (generation, cancel) = request_agent_launch(&mut model);
            if background {
                model.set_foreground(false);
            } else {
                assert!(model.back());
            }
            assert!(model.modal.is_none());
            assert_eq!(cancel.is_cancelled(), background);
            model.take_commands();
            model.apply(Event::Created {
                generation,
                outcome: accepted_agent(),
            });
            assert_eq!(model.page, Page::Workspaces);
            assert!(model.pane.is_none());
            assert!(
                model.visit().unwrap().catalog.as_ref().unwrap().workspaces[1]
                    .panes
                    .iter()
                    .any(|pane| pane.pane_id == "pane-new-claude")
            );
            assert!(model.take_commands().is_empty());
        }
    }

    #[test]
    fn managed_agent_never_opens_or_restores_a_restarted_session() {
        let mut model = workspaces();
        let (generation, cancel) = request_agent_launch(&mut model);
        model.refresh_visit();
        let read = model.visit().unwrap().generation;
        let mut restarted = crate::fixtures::catalog();
        restarted.session.session_instance_id = "restarted".into();
        model.apply(Event::Catalog {
            generation: read,
            result: Ok(restarted),
        });
        assert!(cancel.is_cancelled());
        model.take_commands();
        model.apply(Event::Created {
            generation,
            outcome: accepted_agent(),
        });
        assert_eq!(
            model.visit().unwrap().info().unwrap().session_instance_id,
            "restarted"
        );
        assert_eq!(model.page, Page::Workspaces);
        assert_eq!(
            agent_choices(&model),
            &AgentChoices::Failed(AGENT_TARGET_CHANGED.into())
        );
        assert!(model.take_commands().is_empty());
    }

    #[test]
    fn managed_agent_receipt_preserves_newer_catalog_and_does_not_open_a_vanished_pane() {
        let mut model = workspaces();
        let (generation, _) = request_agent_launch(&mut model);
        let receipt = accepted_agent();
        let CreationOutcome::Accepted { catalog, .. } = &receipt else {
            unreachable!();
        };
        model.refresh_visit();
        let read = model.visit().unwrap().generation;
        let mut newer = crate::fixtures::catalog();
        newer.revision = catalog.revision + 1;
        model.apply(Event::Catalog {
            generation: read,
            result: Ok(newer),
        });
        model.take_commands();
        model.apply(Event::Created {
            generation,
            outcome: receipt,
        });
        assert!(model.open_confirmed_agent());
        assert_eq!(model.page, Page::Workspaces);
        assert!(model.take_commands().is_empty());
        assert_eq!(
            agent_choices(&model),
            &AgentChoices::Failed(AGENT_PANE_GONE.into())
        );
        assert!(
            model.visit().unwrap().catalog.as_ref().unwrap().workspaces[1]
                .panes
                .iter()
                .all(|pane| pane.pane_id != "pane-new-claude")
        );
    }

    #[test]
    fn managed_agent_receipt_leaves_a_new_visit_refresh_in_flight() {
        let mut model = workspaces();
        let (generation, _) = request_agent_launch(&mut model);
        assert!(model.back());
        assert!(model.back());
        model.open_session("cli", "s1", None);
        let read = model.visit().unwrap().generation;
        let receipt = accepted_agent();
        let CreationOutcome::Accepted { catalog, .. } = &receipt else {
            unreachable!();
        };
        let mut newer = crate::fixtures::catalog();
        newer.revision = catalog.revision + 1;
        newer.workspaces[0].workspace_name = "renamed".into();
        model.apply(Event::Created {
            generation,
            outcome: receipt,
        });
        model.apply(Event::Catalog {
            generation: read,
            result: Ok(newer),
        });
        assert!(!model.open_confirmed_agent());
        assert_eq!(
            model.visit().unwrap().catalog.as_ref().unwrap().workspaces[0].workspace_name,
            "renamed"
        );
        assert_eq!(model.page, Page::Workspaces);
    }

    #[test]
    fn managed_agent_rejection_refreshes_only_on_request_and_unknown_locks_creation() {
        for (outcome, error, can_create) in [
            (
                CreationOutcome::Rejected("Claude is no longer available on this host.".into()),
                "Claude is no longer available on this host.".to_owned(),
                true,
            ),
            (
                CreationOutcome::Unknown("SSH ended without a receipt".into()),
                format!("{CREATION_UNKNOWN}\nSSH ended without a receipt"),
                false,
            ),
        ] {
            let mut model = workspaces();
            let (generation, _) = request_agent_launch(&mut model);
            model.apply(Event::Created {
                generation,
                outcome,
            });
            assert_eq!(agent_choices(&model), &AgentChoices::Failed(error));
            model.start_agent(HarnessKind::Claude);
            assert!(model.take_commands().is_empty());
            assert!(model.back());
            assert_eq!(model.creation_allowed(), can_create);
            if can_create {
                request_agent_choices(&mut model, "workspace-docs");
            } else {
                model.open_new_agent("workspace-docs");
                assert!(model.take_commands().is_empty());
            }
        }
    }

    #[test]
    fn unknown_creation_locks_until_a_fresh_catalog() {
        let mut model = ready();
        connected(&mut model);
        model.toggle_session("cli", "s1", true);
        model.open_session("cli", "s1", None);
        let generation = model.visit().unwrap().generation;
        model.apply(Event::Catalog {
            generation,
            result: Ok(crate::fixtures::catalog()),
        });
        model.new_shell("workspace-docs");
        let creating = model
            .visit()
            .unwrap()
            .creation_request
            .as_ref()
            .unwrap()
            .generation;
        model.apply(Event::Created {
            generation: creating,
            outcome: CreationOutcome::Unknown("timeout".into()),
        });
        model.take_commands();
        model.new_shell("workspace-docs");
        assert!(model.take_commands().is_empty());
        assert!(matches!(
            model.visit().unwrap().creation,
            Creation::Unknown(_)
        ));
        model.go_home();
        model.open_session("cli", "s1", None);
        let generation = model.visit().unwrap().generation;
        model.apply(Event::Catalog {
            generation,
            result: Ok(crate::fixtures::catalog()),
        });
        model.take_commands();
        model.new_shell("workspace-docs");
        let commands = model.take_commands();
        assert!(matches!(commands[..], [Command::Create { .. }]));
    }

    #[test]
    fn a_refused_session_says_why_on_its_card() {
        let mut model = workspaces();
        model.open_session("cli", "s1", None);
        let generation = model.visit().unwrap().generation;
        model.apply(Event::Catalog {
            generation,
            result: Err(Fault {
                message: "Session is stopping".into(),
                kind: FaultKind::Refused,
            }),
        });
        assert_eq!(model.page, Page::Home);
        assert!(model.visit().is_none());
        let remote = model.remote("cli").unwrap();
        assert!(remote.connected());
        let reason = Summary::Unavailable("Session is stopping".into());
        assert_eq!(remote.summaries.get("s1"), Some(&reason));
    }

    #[test]
    fn a_catalog_read_that_was_left_changes_nothing() {
        type Leave = fn(&mut Model);
        let leave: [(Page, Leave); 3] = [
            (Page::Pane, |model| model.open_pane("pane-shell")),
            (Page::Chat, |model| model.open_chat("workspace-rune")),
            (Page::Workspaces, |model| {
                model.set_foreground(false);
                model.take_commands();
                model.set_foreground(true);
            }),
        ];
        for kind in [FaultKind::Other, FaultKind::Authority, FaultKind::Refused] {
            for (page, leave) in leave {
                let mut model = workspaces();
                model.open_session("cli", "s1", None);
                let generation = model.visit().unwrap().generation;
                model.take_commands();
                leave(&mut model);
                let conn = model.remote("cli").unwrap().conn.clone();
                let cancel = model.connections.get("cli").cloned().expect("connection");
                model.take_commands();
                model.apply(Event::Catalog {
                    generation,
                    result: Err(Fault {
                        message: "timed out".into(),
                        kind: kind.clone(),
                    }),
                });
                assert_eq!(model.page, page);
                assert_eq!(model.chat.is_some(), page == Page::Chat);
                assert_eq!(model.remote("cli").unwrap().conn, conn);
                assert!(!cancel.is_cancelled() && model.take_commands().is_empty());
                assert!(!model.visit().unwrap().refreshing);
            }
        }
    }

    #[test]
    fn taps_while_a_remote_reconnects_wait_for_it() {
        let mut model = workspaces();
        model.set_foreground(false);
        model.take_commands();
        model.set_foreground(true);
        let (generation, cancel) = connecting(&mut model);
        model.open_pane("pane-shell");
        model.open_chat("workspace-rune");
        model.new_shell("workspace-rune");
        model.open_new_workspace();
        assert!(model.page == Page::Workspaces && model.pane.is_none() && model.chat.is_none());
        assert!(model.modal.is_none());
        assert!(model.take_commands().is_empty());
        let visit = model.visit().unwrap();
        assert_eq!(model.overview_status(visit), Some("Reading sessions…"));
        // From Home too, the overview shows what was read and reads it again later.
        model.go_home();
        model.open_session("cli", "s1", None);
        assert!(model.visit().unwrap().catalog.is_some());
        assert!(!cancel.is_cancelled());
        let sends = |model: &mut Model| {
            (model.take_commands().iter()).any(|command| {
                matches!(
                    command,
                    Command::OpenSession { .. } | Command::WatchUsage { .. }
                )
            })
        };
        assert!(!sends(&mut model));
        model.apply(Event::Discovery {
            remote: "cli".into(),
            generation,
            status: Discovery::Connected(vec![session("s1")]),
        });
        assert!(sends(&mut model));
        model.open_pane("pane-shell");
        assert!(!watches_pane(&mut model));
        let generation = model.visit().unwrap().generation;
        model.apply(Event::Catalog {
            generation,
            result: Ok(crate::fixtures::catalog()),
        });
        assert!(!watches_pane(&mut model)); // The earlier tap was not replayed.
        model.open_pane("pane-shell");
        assert!(watches_pane(&mut model));
    }

    /// Leave the app and return; its remote is still connecting.
    fn come_back(model: &mut Model) -> u64 {
        model.set_foreground(false);
        model.take_commands();
        model.set_foreground(true);
        connecting(model).0
    }

    #[test]
    fn a_file_can_be_removed_from_a_draft_while_its_remote_reconnects() {
        let mut model = chatting();
        let (at, request, _) = start_upload(&mut model, "file.txt");
        let file = uploaded_file(&at, "file.txt");
        model.apply(Event::Uploaded {
            at,
            request,
            result: Ok(file),
        });
        come_back(&mut model);
        model.with_chat(|chat, _| {
            let key = chat.draft().unwrap().files().next().unwrap().key.clone();
            chat.remove_file(&key);
            Vec::new()
        });
        let draft = model.chat.as_ref().unwrap().draft();
        assert!(draft.is_none_or(|draft| draft.files().len() == 0));
        assert!(model.take_commands().is_empty());
    }

    #[test]
    fn a_reconnecting_chat_closes_its_image_and_discards_its_draft_but_sends_nothing() {
        let mut model = chatting();
        model.chat.as_mut().unwrap().viewer = Some(crate::chat::Viewer {
            key: Key::full("message-2", crate::fixtures::SCREENSHOT),
            title: "screenshot".into(),
            fallback: "screenshot".into(),
        });
        let (request, _) = start_post(&mut model, "possibly sent");
        posted(
            &mut model,
            request,
            PostOutcome::Unknown("receipt lost".into()),
        );
        let generation = come_back(&mut model);

        assert!(model.chat.as_ref().unwrap().viewer.is_some());
        model.with_chat(|chat, _| chat.close_image());
        model.with_chat(|chat, _| {
            chat.discard();
            Vec::new()
        });
        let hide = Key::new("message-2", crate::fixtures::SCREENSHOT, false);
        model.with_chat(|chat, _| {
            let visit = chat.reader.images.visit();
            chat.image_seen(&hide, 0, false, visit)
        });
        model.with_chat(|chat, _| {
            chat.toggle_attachments(2);
            chat.toggle_attachments(2)
        });
        let chat = model.chat.as_ref().unwrap();
        assert!(chat.viewer.is_none() && !chat.can_discard());

        let selected = chat.channel_name().to_owned();
        type Read = fn(&mut Chat, u64) -> Vec<Command>;
        let reads: [Read; 3] = [
            |chat, generation| chat.choose(generation, "channel-team"),
            Chat::page_channels,
            Chat::retry,
        ];
        for read in reads {
            model.with_connected_chat(read);
        }
        let refused: [Read; 5] = [
            |chat, _| chat.send(),
            |chat, _| chat.load_older(),
            |chat, _| chat.load_latest(),
            |chat, _| chat.open_image("message-2", crate::fixtures::SCREENSHOT),
            |chat, _| chat.toggle_preview("message-2", crate::fixtures::SCREENSHOT),
        ];
        for refused in refused {
            model.with_chat(refused);
        }
        let chat = model.chat.as_mut().unwrap();
        assert!(chat.viewer.is_none() && chat.begin_pick().is_none());
        assert_eq!(chat.channel_name(), selected);
        assert!(model.take_commands().is_empty());

        model.apply(Event::Discovery {
            remote: "cli".into(),
            generation,
            status: Discovery::Connected(vec![session("s1")]),
        });
        assert!(
            (model.take_commands().iter())
                .any(|command| matches!(command, Command::WatchChannel { .. }))
        );
    }

    #[test]
    fn a_workspace_form_needs_a_fresh_submit_after_reconnect() {
        let mut model = workspaces();
        model.open_new_workspace();
        model.set_foreground(false);
        model.take_commands();
        model.set_foreground(true);
        let (generation, _) = connecting(&mut model);
        model.create_workspace("notes");
        assert!(model.take_commands().is_empty());

        model.apply(Event::Discovery {
            remote: "cli".into(),
            generation,
            status: Discovery::Connected(vec![session("s1")]),
        });
        assert!(matches!(
            model.modal,
            Some(Modal::NewWorkspace { error: None, .. })
        ));
        let commands = model.take_commands();
        assert!(
            commands
                .iter()
                .any(|command| matches!(command, Command::OpenSession { .. }))
        );
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, Command::Create { .. }))
        );
        model.create_workspace("notes");
        assert!(model.take_commands().is_empty());
        let generation = model.visit().unwrap().generation;
        model.apply(Event::Catalog {
            generation,
            result: Ok(crate::fixtures::catalog()),
        });
        assert!(
            !model
                .take_commands()
                .iter()
                .any(|command| matches!(command, Command::Create { .. }))
        );
        model.create_workspace("notes");
        assert!(matches!(
            model.take_commands().as_slice(),
            [Command::Create { workspace: None, name: Some(name), .. }] if name == "notes"
        ));
    }

    #[test]
    fn a_pane_resumed_early_attaches_once_its_remote_is_back() {
        let (mut model, _) = typing();
        assert!(model.pane_input(PaneInput::Text("a".into())));
        model.set_foreground(false);
        model.take_commands();
        model.set_foreground(true);
        let (generation, cancel) = connecting(&mut model);
        model.resume_pane();
        assert!(!watches_pane(&mut model) && !cancel.is_cancelled());
        assert!(model.page == Page::Pane && model.pane.as_ref().unwrap().paused);
        model.apply(Event::Discovery {
            remote: "cli".into(),
            generation,
            status: Discovery::Connected(vec![session("s1")]),
        });
        assert!(watches_pane(&mut model));
    }

    #[test]
    fn a_session_that_stopped_meanwhile_is_explained_on_home() {
        let mut model = workspaces();
        model.set_foreground(false);
        model.take_commands();
        model.set_foreground(true);
        let (generation, _) = connecting(&mut model);
        model.apply(Event::Discovery {
            remote: "cli".into(),
            generation,
            status: Discovery::Connected(vec![session("s2")]),
        });
        assert_eq!(model.page, Page::Home);
        assert!(model.visit().is_none());
        assert_eq!(model.push.notice, SESSION_GONE);
    }

    #[test]
    fn a_refused_key_cannot_hand_its_cache_to_a_password_visit() {
        type Open = fn(&mut Model);
        let pages: [Open; 3] = [
            |_| {},
            |model| model.open_pane("pane-shell"),
            |model| model.open_chat("workspace-rune"),
        ];
        for open in pages {
            let mut model = workspaces();
            model.receive_usage(crate::fixtures::usage(crate::chat::now_ms()));
            open(&mut model);
            model.set_foreground(false);
            let usage = &model.visit().unwrap().usage;
            assert!(usage.projection.is_some() && !usage.current);
            model.take_commands();
            model.set_foreground(true);
            let (generation, _) = connecting(&mut model);
            model.apply(Event::Discovery {
                remote: "cli".into(),
                generation,
                status: Discovery::Failed(Fault {
                    message: "SSH public-key authentication rejected".into(),
                    kind: FaultKind::Password,
                }),
            });
            assert_eq!(model.page, Page::Manage);
            assert_eq!(
                failure(&model, "cli"),
                "SSH public-key authentication rejected"
            );
            assert_eq!(model.message, None);
            assert!(matches!(model.modal, Some(Modal::Password { .. })));
            assert!(model.visit().is_none() && model.chat.is_none());
            assert!(model.remote("cli").unwrap().sessions.is_none());

            model.submit_password("fixture".into());
            discovered(&mut model);
            model.open_session("cli", "s1", None);
            assert!(model.visit().unwrap().catalog.is_none());
            assert!(!model.visit_ready());
            read_workspaces(&mut model, "password-only");
            assert!(model.visit_ready());
            model.set_foreground(false);
            assert!(model.visit().is_none());
            assert!(model.remote("cli").unwrap().sessions.is_none());
        }
    }

    #[test]
    fn a_failed_reconnect_keeps_the_paused_panes_unconfirmed_input_warning() {
        let (mut model, _) = typing();
        assert!(model.pane_input(PaneInput::Text("one key".into())));
        model.set_foreground(false);
        model.take_commands();
        model.set_foreground(true);
        let (generation, _) = connecting(&mut model);
        let pane = model.pane.as_ref().expect("paused pane");
        assert_eq!(
            pane.message(),
            Some(format!("Pane watching paused.\n{QUEUED_INPUT_UNKNOWN}").as_str())
        );
        model.resume_pane();
        let pane = model.pane.as_ref().expect("paused pane");
        assert_eq!(
            pane.message(),
            Some(format!("Reconnecting…\n{QUEUED_INPUT_UNKNOWN}").as_str())
        );

        model.apply(Event::Discovery {
            remote: "cli".into(),
            generation,
            status: Discovery::Failed(Fault::other("connection refused")),
        });
        assert_eq!(model.page, Page::Manage);
        let warning = Some((QUEUED_INPUT_UNKNOWN.to_owned(), true));
        assert_eq!(failure(&model, "cli"), "connection refused");
        assert_eq!(model.message, warning);
        assert!(!watches_pane(&mut model));

        model.retry("cli");
        discovered(&mut model);
        assert_eq!(model.message, warning);
    }

    #[test]
    fn connecting_again_drops_only_its_own_refusal_and_no_unconfirmed_post() {
        let mut model = chatting();
        start_post(&mut model, "possibly sent");
        let mut other = fixed();
        other.id = "other".into();
        model.apply(Event::Hosts {
            hosts: Ok(vec![fixed(), other]),
            writable: false,
        });
        model.set_foreground(false);
        model.take_commands();
        model.set_foreground(true);
        let (stale, _) = connecting(&mut model);
        let refused = |remote: &str, generation| Event::Discovery {
            remote: remote.into(),
            generation,
            status: Discovery::Failed(Fault::other("connection refused")),
        };
        model.apply(refused("cli", stale));
        let warning = Some((POST_UNKNOWN.to_owned(), true));
        assert_eq!(model.page, Page::Manage);
        assert_eq!(model.message, warning);

        model.toggle_connection("other", true);
        let (generation, _) = connecting(&mut model);
        model.apply(refused("other", generation));
        assert_eq!(model.message, warning);

        model.retry("cli");
        discovered(&mut model);
        model.apply(refused("cli", stale));
        assert!(model.remote("cli").unwrap().connected());
        assert_eq!(failure(&model, "other"), "connection refused");
        assert_eq!(model.message, warning);
    }

    #[test]
    fn a_lost_connection_returns_to_manage_and_connects_again() {
        for (kind, reconnects) in [(FaultKind::Other, true), (FaultKind::Authority, false)] {
            let (mut model, generation) = typing();
            let remote = model.pane.as_ref().unwrap().remote.clone();
            model.take_commands();
            model.apply(Event::PaneEnded(
                generation,
                Err(Fault {
                    message: "early eof".into(),
                    kind,
                }),
            ));
            assert_eq!(model.page, Page::Manage);
            assert_eq!(model.visits.is_empty(), !reconnects);
            assert!(model.pane.is_none());
            // The card keeps the reason unless its remote reconnects by itself.
            let reason = "Pane watch ended: early eof";
            if reconnects {
                assert_eq!(model.message, Some((reason.into(), true)));
            } else {
                assert_eq!(failure(&model, "cli"), reason);
                assert_eq!(model.message, None);
            }
            let connects = model.take_commands().iter().any(
                |command| matches!(command, Command::Connect { host, .. } if host.id == remote),
            );
            assert_eq!(connects, reconnects);
        }
    }

    fn list_refusal() -> Fault {
        Fault {
            message: "Bkpr session catalog exited with status 7:\nSession registry unavailable"
                .into(),
            kind: FaultKind::SessionList,
        }
    }

    #[test]
    fn completed_discovery_failure_requires_explicit_retry_even_after_resume() {
        let mut model = ready();
        model.open_manage();
        model.toggle_connection("cli", true);
        let (generation, _) = connecting(&mut model);
        let refused = list_refusal();
        model.apply(Event::Discovery {
            remote: "cli".into(),
            generation,
            status: Discovery::Failed(refused.clone()),
        });

        model.set_foreground(false);
        model.set_foreground(true);
        assert_eq!(failure(&model, "cli"), refused.message);
        assert!(model.remote("cli").unwrap().sessions.is_none());
        assert!(!model.take_commands().iter().any(|command| {
            matches!(
                command,
                Command::Connect { .. } | Command::ListSessions { .. }
            )
        }));

        model.retry("cli");
        let (retried, _) = connecting(&mut model);
        assert_ne!(generation, retried);
        model.apply(Event::Discovery {
            remote: "cli".into(),
            generation: retried,
            status: Discovery::Connected(vec![session("recovered")]),
        });
        let remote = model.remote("cli").unwrap();
        assert!(remote.connected());
        assert_eq!(
            remote.sessions.as_deref(),
            Some(&[session("recovered")][..])
        );
    }

    #[test]
    fn completed_refresh_failure_keeps_list_and_selection_until_a_successful_retry() {
        let mut model = ready();
        connected(&mut model);
        model.toggle_session("cli", "s1", true);
        model.open_manage();
        let generation = model.remote("cli").unwrap().generation;
        model.take_commands();
        model.go_home();
        model.apply(Event::Sessions {
            remote: "cli".into(),
            generation,
            result: Err(list_refusal()),
        });
        model.open_manage();
        let remote = model.remote("cli").unwrap();
        assert!(remote.connected());
        assert_eq!(
            remote.sessions.as_deref(),
            Some(&[session("s1"), session("s2")][..])
        );
        assert_eq!(
            remote.session_refresh_error.as_deref(),
            Some(list_refusal().message.as_str())
        );
        model.toggle_session("cli", "s2", true);
        assert_eq!(model.remote("cli").unwrap().picks, ["s1"]);
        assert!(!model.take_commands().iter().any(|command| {
            matches!(
                command,
                Command::Connect { .. } | Command::Disconnect(_) | Command::ListSessions { .. }
            )
        }));

        model.retry("cli");
        model.go_home();
        model.open_manage();
        model.retry("cli");
        let refreshes: Vec<_> = model
            .take_commands()
            .into_iter()
            .filter_map(|command| match command {
                Command::ListSessions { generation, .. } => Some(generation),
                _ => None,
            })
            .collect();
        let [retried] = refreshes[..] else {
            panic!("expected exactly one refresh, got {refreshes:?}");
        };
        model.apply(Event::Sessions {
            remote: "cli".into(),
            generation,
            result: Ok(vec![session("superseded")]),
        });
        assert!(model.remote("cli").unwrap().refreshing_sessions);
        assert!(model.remote("cli").unwrap().session_refresh_error.is_some());
        model.apply(Event::Sessions {
            remote: "cli".into(),
            generation: retried,
            result: Ok(vec![session("s1"), session("new")]),
        });
        let remote = model.remote("cli").unwrap();
        assert!(remote.session_refresh_error.is_none());
        assert_eq!(
            remote.sessions.as_deref(),
            Some(&[session("s1"), session("new")][..])
        );
        assert_eq!(remote.picks, ["s1"]);
    }

    #[test]
    fn a_refused_refresh_keeps_the_exact_selection_until_the_device_key_is_forgotten() {
        let mut model = ready();
        connected(&mut model);
        model.toggle_session("cli", "s1", true);
        model.open_manage();
        model.apply(Event::Sessions {
            remote: "cli".into(),
            generation: model.remote("cli").unwrap().generation,
            result: Err(list_refusal()),
        });

        model.go_home();
        model.take_commands();
        model.open_session("cli", "s1", None);
        assert!(model.take_commands().iter().any(|command| {
            matches!(command, Command::OpenSession { remote, session: selected, .. }
                if remote == "cli" && *selected == session("s1"))
        }));

        model.set_foreground(false);
        model.set_foreground(true);
        assert_eq!(model.page, Page::Workspaces);
        assert!(model.remote_offline("cli"));
        assert_eq!(failure(&model, "cli"), list_refusal().message);
        assert!(
            !model
                .take_commands()
                .iter()
                .any(|command| matches!(command, Command::Connect { .. }))
        );

        model.toggle_forget(true);
        model.forget_key();
        assert!(
            model
                .take_commands()
                .iter()
                .any(|command| matches!(command, Command::ForgetKey))
        );
        model.apply(Event::KeyForgotten(Ok(())));
        model.apply(Event::Hosts {
            hosts: Ok(vec![fixed()]),
            writable: false,
        });
        let remote = model.remote("cli").unwrap();
        assert_eq!(remote.conn, Conn::Off);
        assert!(remote.sessions.is_none() && remote.picks.is_empty());
    }

    #[test]
    fn a_failed_session_refresh_retires_only_its_own_remote() {
        let failed = |generation, kind: &FaultKind| Event::Sessions {
            remote: "cli".into(),
            generation,
            result: Err(Fault {
                message: "early eof".into(),
                kind: kind.clone(),
            }),
        };
        for (kind, reconnects) in [(FaultKind::Other, true), (FaultKind::Authority, false)] {
            let mut model = ready();
            let mut other = fixed();
            other.id = "other".into();
            model.apply(Event::Hosts {
                hosts: Ok(vec![fixed(), other]),
                writable: false,
            });
            for id in ["cli", "other"] {
                model.toggle_connection(id, true);
                let (generation, _) = connecting(&mut model);
                model.apply(Event::Discovery {
                    remote: id.into(),
                    generation,
                    status: Discovery::Connected(vec![session("s1")]),
                });
            }
            model.open_manage();
            let generation = model.remote("cli").unwrap().generation;
            model.go_home();
            model.take_commands();
            model.apply(failed(generation, &kind));
            assert!(!model.remote("cli").unwrap().connected());
            assert!(model.remote("other").unwrap().connected());
            assert_eq!(model.page, Page::Home);
            if reconnects {
                assert!(model.remote_offline("cli"));
            } else {
                assert_eq!(
                    failure(&model, "cli"),
                    "Could not refresh sessions: early eof"
                );
                assert!(model.remote("cli").unwrap().sessions.is_none());
            }
            let commands = model.take_commands();
            let disconnected: Vec<_> = (commands.iter())
                .filter_map(|command| match command {
                    Command::Disconnect(id) => Some(id.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(disconnected, ["cli"]);
            assert_eq!(
                commands.iter().any(
                    |command| matches!(command, Command::Connect { host, .. } if host.id == "cli")
                ),
                reconnects
            );
        }
    }

    #[test]
    fn a_delayed_list_timeout_does_not_close_or_grant_input_to_the_pane() {
        let mut model = workspaces();
        model.back();
        model.open_manage();
        let listing = model.remote("cli").unwrap().generation;
        model.back();
        model.open_session("cli", "s1", None);
        model.open_pane("pane-shell");
        let watch = model.pane.as_ref().unwrap().generation;
        model.apply(Event::Running(watch, true));
        model.take_commands();

        model.apply(Event::Sessions {
            remote: "cli".into(),
            generation: listing,
            result: Err(Fault::other("list deadline expired")),
        });
        assert_eq!(model.page, Page::Pane);
        assert!(model.remote("cli").unwrap().connected());
        assert!(!model.pane_input(PaneInput::Text("before grant".into())));
        assert!(model.take_commands().is_empty());
        model.apply(Event::Input(watch, PaneInputOutcome::Enabled, None));
        assert!(model.pane_input(PaneInput::Text("after grant".into())));
    }

    #[test]
    fn a_delayed_catalog_timeout_does_not_interrupt_another_sessions_chat_or_post() {
        let mut model = workspaces();
        model.back();
        model.open_session("cli", "s2", None);
        let abandoned = model.visit().unwrap().generation;
        model.back();
        model.open_session("cli", "s1", None);
        model.open_chat("workspace-rune");
        make_chat_live(&mut model);
        let (_, cancel) = start_post(&mut model, "one dispatch");

        model.apply(Event::Catalog {
            generation: abandoned,
            result: Err(Fault::other("inspection deadline expired")),
        });
        assert_eq!(model.page, Page::Chat);
        let chat = model.chat.as_ref().unwrap();
        assert!(chat.live());
        assert_eq!(chat.draft().unwrap().text, "one dispatch");
        assert!(!cancel.is_cancelled());
        assert!(model.take_commands().is_empty());
    }

    #[test]
    fn paused_pane_and_chat_return_to_the_list_refusal_and_wait_for_retry() {
        for page in [Page::Pane, Page::Chat] {
            let mut model = workspaces();
            model.back();
            model.open_manage();
            model.apply(Event::Sessions {
                remote: "cli".into(),
                generation: model.remote("cli").unwrap().generation,
                result: Err(list_refusal()),
            });
            model.back();
            model.open_session("cli", "s1", None);
            if page == Page::Pane {
                model.open_pane("pane-shell");
            } else {
                model.open_chat("workspace-rune");
                make_chat_live(&mut model);
                model.with_chat(|chat, _| {
                    chat.edit("unsent".into(), Selection::default());
                    Vec::new()
                });
            }
            assert_eq!(model.page, page);
            model.set_foreground(false);
            model.take_commands();

            model.set_foreground(true);
            assert_eq!(model.page, Page::Manage);
            assert_eq!(failure(&model, "cli"), list_refusal().message);
            assert!(model.remote_offline("cli"));
            assert!(model.visit().unwrap().catalog.is_some());
            assert!(model.pane.is_none());
            if page == Page::Chat {
                let chat = model.chat.as_ref().unwrap();
                assert!(!chat.live());
                assert_eq!(chat.draft().unwrap().text, "unsent");
            }
            assert!(!model.take_commands().iter().any(|command| matches!(
                command,
                Command::Connect { .. }
                    | Command::ListSessions { .. }
                    | Command::WatchPane { .. }
                    | Command::WatchChannel { .. }
                    | Command::PaneInput { .. }
                    | Command::Post { .. }
            )));

            model.retry("cli");
            discovered(&mut model);
            assert_eq!(model.page, Page::Manage);
            assert!(!model.take_commands().iter().any(|command| matches!(
                command,
                Command::WatchPane { .. }
                    | Command::WatchChannel { .. }
                    | Command::PaneInput { .. }
                    | Command::Post { .. }
            )));
        }
    }

    #[test]
    fn usage_follows_the_session_runtime_and_its_name() {
        let usage = || crate::fixtures::usage(crate::chat::now_ms());
        let mut model = workspaces();
        model.receive_usage(usage());
        model.go_home();
        for (name, instance, watches, keeps) in [
            ("rune-mobile", "instance-1", false, true),
            ("renamed", "instance-1", true, true),
            ("renamed", "instance-2", true, false),
        ] {
            model.open_session("cli", "s1", None);
            model.take_commands();
            let visit = model.visit().unwrap();
            let (generation, previous) = (visit.generation, visit.usage.generation);
            let mut catalog = crate::fixtures::catalog();
            catalog.session.name = name.into();
            catalog.session.session_instance_id = instance.into();
            let session = catalog.session.clone();
            model.apply(Event::Catalog {
                generation,
                result: Ok(catalog),
            });
            let watched = (model.take_commands().into_iter()).find_map(|command| match command {
                Command::WatchUsage { session, .. } => Some(session),
                _ => None,
            });
            assert_eq!(watched, watches.then_some(session));
            // A replaced watch may still deliver what it had read.
            model.apply(Event::Usage {
                generation: previous,
                result: Ok(usage()),
            });
            let shown = &model.visit().unwrap().usage;
            assert_eq!(shown.current, !watches);
            assert_eq!(shown.projection.is_some(), keeps);
            model.go_home();
        }
    }

    #[test]
    fn a_refused_key_asks_for_a_password_once_and_installs_nothing_unasked() {
        let mut model = ready();
        model.open_manage();
        model.toggle_connection("cli", true);
        let refuse = |model: &mut Model| {
            let generation = model.remote("cli").unwrap().generation;
            model.apply(Event::Discovery {
                remote: "cli".into(),
                generation,
                status: Discovery::Failed(Fault {
                    message: "SSH public-key authentication rejected".into(),
                    kind: FaultKind::Password,
                }),
            });
        };
        refuse(&mut model);
        assert!(matches!(
            &model.modal,
            Some(Modal::Password { remote, install: false, .. }) if remote == "cli"
        ));
        model.submit_password("wrong".into());
        refuse(&mut model);
        assert_eq!(model.modal, None);
        model.retry("cli");
        refuse(&mut model);
        assert!(matches!(model.modal, Some(Modal::Password { .. })));
    }

    #[test]
    fn a_new_workspace_page_waits_for_its_outcome() {
        for (outcome, open, error) in [
            (
                CreationOutcome::Accepted {
                    catalog: crate::fixtures::catalog(),
                    pane_id: "pane-shell".into(),
                },
                false,
                None,
            ),
            (
                CreationOutcome::Rejected("refused".into()),
                true,
                Some("refused"),
            ),
        ] {
            let mut model = ready();
            connected(&mut model);
            model.toggle_session("cli", "s1", true);
            model.open_session("cli", "s1", None);
            let generation = model.visit().unwrap().generation;
            model.apply(Event::Catalog {
                generation,
                result: Ok(crate::fixtures::catalog()),
            });
            model.open_new_workspace();
            model.create_workspace("Bench");
            assert!(model.back());
            assert!(model.modal.is_some() && model.creating());
            let generation = model
                .visit()
                .unwrap()
                .creation_request
                .as_ref()
                .unwrap()
                .generation;
            model.apply(Event::Created {
                generation,
                outcome,
            });
            assert_eq!(model.modal.is_some(), open);
            assert_eq!(model.visit().unwrap().creation.error(), error);
        }
    }

    #[test]
    fn workspace_names_are_validated() {
        let mut model = workspaces();
        model.open_new_workspace();
        let opened = model.modal.clone().expect("form");
        model.create_workspace("  ");
        let invalid = model.modal.clone().expect("form");
        assert_eq!(
            invalid,
            Modal::NewWorkspace {
                error: Some("Enter a workspace name.".into()),
                form: opened.form(),
            }
        );
        assert!(model.back());
        model.open_new_workspace();
        assert_ne!(model.modal.as_ref().expect("form").form(), opened.form());
    }

    /// A private hosts file with one saved remote, removed when dropped.
    struct HostsFile(std::path::PathBuf);

    impl HostsFile {
        fn new(name: &str, profile: HostProfile) -> Self {
            let dir = format!("bkpr-rune-model-{name}-{}", std::process::id());
            let dir = std::env::temp_dir().join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            let file = Self(dir);
            file.apply(Change::Add(profile));
            file
        }

        fn path(&self) -> std::path::PathBuf {
            self.0.join("hosts.json")
        }

        fn apply(&self, change: Change) {
            crate::hosts::apply(&self.path(), change).unwrap();
        }

        fn load(&self) -> Vec<HostEntry> {
            crate::hosts::load(Some(&self.path()), &[]).unwrap()
        }

        fn saved(&self) -> SavedProfile {
            self.load()[0].saved.clone().unwrap()
        }

        fn enable(&self, enabled: bool) {
            self.apply(Change::Enable {
                saved: self.saved(),
                credential: key().fingerprint,
                enabled,
            });
        }

        fn listed(&self) -> Event {
            Event::Hosts {
                hosts: Ok(self.load()),
                writable: true,
            }
        }

        /// The app started anew with this file and the device key.
        fn start(&self) -> Model {
            let mut model = ready();
            model.apply(self.listed());
            model
        }
    }

    impl Drop for HostsFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The saved remotes of a store holding only `profile`.
    fn stored(name: &str, profile: HostProfile, enabled: bool) -> Vec<HostEntry> {
        let file = HostsFile::new(name, profile);
        if enabled {
            file.enable(true);
        }
        file.load()
    }

    #[test]
    fn a_failed_save_or_delete_connects_the_remote_again() {
        type Intent = fn(&mut Model, &str);
        let intents: [Intent; 2] = [
            |model, id| {
                model.open_manage();
                model.edit_remote(Some(id));
                let fields = ProfileFields {
                    address: "new.example.org",
                    username: "me",
                    binary: "",
                    pin: "",
                };
                model.save_profile(&fields, true);
            },
            |model, id| model.delete_remote(id),
        ];
        let hosts = stored("retired", fixed().profile, true);
        let id = hosts[0].id.as_str();
        for intent in intents {
            let mut model = ready();
            let listed = || Event::Hosts {
                hosts: Ok(hosts.clone()),
                writable: true,
            };
            model.apply(listed());
            let (generation, _) = connecting(&mut model);
            model.apply(Event::Discovery {
                remote: id.into(),
                generation,
                status: Discovery::Connected(vec![session("s1")]),
            });
            assert!(model.remote(id).unwrap().connected());
            intent(&mut model, id);
            let remote = model.remote(id).unwrap();
            assert!(remote.conn == Conn::Off && remote.sessions.is_none());
            let stored = (model.take_commands().into_iter()).find_map(|command| match command {
                Command::Store { generation, .. } => Some(generation),
                _ => None,
            });
            model.apply(Event::Stored {
                generation: stored.expect("store"),
                result: Err("disk full".into()),
            });
            model.apply(listed());
            connecting(&mut model);
            assert!(matches!(
                model.remote(id).unwrap().conn,
                Conn::Connecting(_)
            ));
        }
    }

    #[test]
    fn unpinned_remote_shows_its_fingerprint_before_any_trust() {
        let mut model = ready();
        let profile = HostProfile::new("tower.example.org", "me", "", "").unwrap();
        let hosts = stored("unpinned", profile, false);
        let id = hosts[0].id.clone();
        model.apply(Event::Hosts {
            hosts: Ok(hosts),
            writable: true,
        });
        model.page = Page::Manage;
        model.toggle_connection(&id, true);
        let commands = model.take_commands();
        let Some(Command::Probe { generation, .. }) = commands.first() else {
            panic!("expected a probe");
        };
        model.apply(Event::Probed {
            remote: id.clone(),
            generation: *generation,
            result: Ok(HostKey {
                pin_line: "ssh-ed25519 AAAA".into(),
                fingerprint: "SHA256:host".into(),
            }),
        });
        assert!(matches!(model.modal, Some(Modal::Verify { .. })));
        model.resolve_verification(false);
        assert!(model.take_commands().is_empty());
    }

    #[test]
    fn a_host_key_never_replaces_another_question() {
        let mut model = ready();
        let mut hosts = Vec::new();
        for name in ["one", "two"] {
            let profile = HostProfile::new(&format!("{name}.example.org"), "me", "", "").unwrap();
            hosts.extend(stored(name, profile, false));
        }
        let ids = [hosts[0].id.clone(), hosts[1].id.clone()];
        model.apply(Event::Hosts {
            hosts: Ok(hosts),
            writable: true,
        });
        model.page = Page::Manage;
        let probe = |model: &mut Model, id: &str| {
            model.toggle_connection(id, true);
            match model.take_commands().as_slice() {
                [Command::Probe { generation, .. }] => Some(*generation),
                [] => None,
                _ => panic!("expected at most a probe"),
            }
        };
        let read = |model: &mut Model, id: &str, generation| {
            model.apply(Event::Probed {
                remote: id.to_owned(),
                generation,
                result: Ok(HostKey {
                    pin_line: "ssh-ed25519 AAAA".into(),
                    fingerprint: "SHA256:host".into(),
                }),
            });
        };

        // The first is still being read, then waits for its answer.
        let first = probe(&mut model, &ids[0]).expect("the first is read");
        assert_eq!(probe(&mut model, &ids[1]), None);
        assert_eq!(model.message, Some((ONE_HOST_KEY.into(), true)));
        read(&mut model, &ids[0], first);
        assert_eq!(probe(&mut model, &ids[1]), None);
        assert!(matches!(&model.modal, Some(Modal::Verify { remote, .. }) if *remote == ids[0]));

        // Once answered, the second can be read. A password form opened meanwhile stays.
        model.resolve_verification(false);
        let second = probe(&mut model, &ids[1]).expect("the second is read");
        let form = Modal::Password {
            remote: ids[0].clone(),
            install: false,
            form: Occurrence::fresh(),
        };
        model.modal = Some(form.clone());
        read(&mut model, &ids[1], second);
        assert_eq!(model.modal, Some(form));
        assert!(matches!(
            &model.remote(&ids[1]).unwrap().conn,
            Conn::Failed(fault) if fault.message == HOST_KEY_UNSEEN
        ));

        model.modal = None;
        model.retry(&ids[1]);
        assert!(matches!(
            model.take_commands().as_slice(),
            [Command::Probe { .. }]
        ));
    }

    /// A model typing into a running pane, with the generation of that watch.
    fn typing() -> (Model, u64) {
        let mut model = ready();
        connected(&mut model);
        model.toggle_session("cli", "s1", true);
        model.open_session("cli", "s1", None);
        let generation = model.visit().unwrap().generation;
        model.apply(Event::Catalog {
            generation,
            result: Ok(crate::fixtures::catalog()),
        });
        model.open_pane("pane-shell");
        let generation = model.pane.as_ref().unwrap().generation;
        model.take_commands();
        model.apply(Event::Running(generation, true));
        assert_eq!(model.pane.as_ref().unwrap().input, InputState::Enabling);
        model.apply(Event::Input(generation, PaneInputOutcome::Enabled, None));
        (model, generation)
    }

    #[test]
    fn input_is_enabled_once_running_and_ambiguity_blocks_it() {
        let (mut model, generation) = typing();
        let line = model.submit_line("ls".into());
        assert!(line.is_some());
        assert_eq!(model.submit_line("again".into()), None);
        model.apply(Event::Input(
            generation,
            PaneInputOutcome::EnterUnknown,
            line,
        ));
        let pane = model.pane.as_ref().unwrap();
        assert_eq!(pane.input, InputState::Blocked);
        assert_eq!(pane.message(), Some(ENTER_UNKNOWN));
    }

    const ENTER: Option<PhysicalKeyCode> = Some(PhysicalKeyCode::Enter);

    fn enter() -> PaneInput {
        PaneInput::Key {
            key: "Enter".into(),
            modifiers: 0,
            repeat: false,
        }
    }

    /// The pane inputs queued since the last call, as logged.
    fn inputs(model: &mut Model) -> Vec<String> {
        (model.take_commands().iter())
            .filter(|command| matches!(command, Command::PaneInput { .. }))
            .map(Command::summary)
            .collect()
    }

    /// A pane that refused its second key while the first is still queued.
    fn refused() -> (Model, u64) {
        let (mut model, generation) = typing();
        for _ in 0..2 {
            assert!(model.pane_key(PaneInput::Text(")".into()), None, false));
        }
        model.take_commands();
        let full = PaneInputSubmitError::Full;
        model.apply(Event::InputRefused(generation, full, None));
        assert!(model.pane.as_ref().unwrap().refused());
        (model, generation)
    }

    /// Press Continue for the refusal on screen.
    fn check_line(model: &mut Model) {
        let InputState::Refused(refusal) = model.pane.as_ref().unwrap().input else {
            panic!("input was not refused");
        };
        model.continue_input(refusal);
    }

    #[test]
    fn a_refused_key_stops_input_until_the_user_continues() {
        let (mut model, generation) = refused();
        check_line(&mut model);
        assert!(model.pane.as_ref().unwrap().refused(), "a key is unsettled");
        model.apply(Event::Input(generation, PaneInputOutcome::NoBytes, None));
        for running in [false, true] {
            model.apply(Event::Running(generation, running));
        }
        assert!(!model.pane_key(enter(), ENTER, false));
        assert_eq!(model.submit_line("ls".into()), None);
        assert_eq!(model.pane.as_ref().unwrap().message(), Some(INPUT_FULL));
        assert!(inputs(&mut model).is_empty(), "sent or resumed by itself");

        let first = model.pane.as_ref().unwrap().input;
        check_line(&mut model);
        assert!(
            !model.pane_key(enter(), ENTER, false),
            "input is not granted yet"
        );
        assert_eq!(inputs(&mut model), ["enable input"]);
        model.apply(Event::Input(generation, PaneInputOutcome::Enabled, None));
        assert!(
            !model.pane_key(enter(), ENTER, true),
            "held since the refusal"
        );
        assert!(inputs(&mut model).is_empty(), "something was replayed");
        let other = Some(PhysicalKeyCode::KeyA);
        assert!(model.pane_key(PaneInput::Text("a".into()), other, false));
        assert!(!model.pane_key(enter(), ENTER, true), "still held");
        assert!(!model.pane_key(enter(), None, true), "held, perhaps");
        assert_eq!(inputs(&mut model), ["send text"]);
        model.apply(Event::Input(generation, PaneInputOutcome::Accepted, None));
        assert!(model.pane_key(enter(), ENTER, false));
        assert!(model.pane_key(enter(), ENTER, true));
        assert_eq!(inputs(&mut model), ["send key Enter"; 2]);

        // A late press for the first refusal does not answer the next one.
        for _ in 0..2 {
            let full = PaneInputSubmitError::Full;
            model.apply(Event::InputRefused(generation, full, None));
        }
        let InputState::Refused(first) = first else {
            panic!("input was not refused");
        };
        model.continue_input(first);
        assert!(model.pane.as_ref().unwrap().refused());
        model.modal = Some(Modal::Password {
            remote: "cli".into(),
            install: false,
            form: Occurrence::fresh(),
        });
        check_line(&mut model);
        assert!(model.pane.as_ref().unwrap().refused(), "pressed unseen");
        model.modal = None;
        check_line(&mut model);
        assert_eq!(inputs(&mut model), ["enable input"]);
    }

    #[test]
    fn a_key_refused_by_the_app_itself_stops_input_too() {
        let (mut model, generation) = typing();
        while model.pane_key(PaneInput::Text("a".into()), None, false) {}
        let sent = model.pane.as_ref().unwrap().pending;
        model.take_commands();
        for _ in 0..sent {
            model.apply(Event::Input(generation, PaneInputOutcome::Accepted, None));
            assert!(!model.pane_key(enter(), ENTER, false));
        }
        assert!(inputs(&mut model).is_empty());
        check_line(&mut model);
        assert_eq!(inputs(&mut model), ["enable input"]);
    }

    /// The pane runs again without being given input unasked; Continue then asks for it.
    fn waits_for_the_user(model: &mut Model) {
        let generation = model.pane.as_ref().unwrap().generation;
        model.take_commands();
        check_line(model);
        assert!(model.pane.as_ref().unwrap().refused(), "nothing to check");
        model.apply(Event::Running(generation, true));
        assert!(!model.pane_key(enter(), ENTER, false));
        assert!(inputs(model).is_empty(), "resumed by itself");
        check_line(model);
        assert_eq!(inputs(model), ["enable input"]);
    }

    #[test]
    fn a_refusal_stays_with_its_pane_when_that_is_left_or_paused() {
        type Return = fn(&mut Model);
        let returns: [Return; 2] = [
            |model| {
                model.back();
                model.open_pane("pane-shell");
            },
            |model| {
                model.set_foreground(false);
                model.set_foreground(true);
                discovered(model);
                model.resume_pane();
            },
        ];
        for again in returns {
            let (mut model, _) = refused();
            again(&mut model);
            waits_for_the_user(&mut model);
            again(&mut model);
            assert!(!model.pane.as_ref().unwrap().refused(), "asked twice");

            // The refusal is reported only once its watch has ended.
            let (mut model, generation) = typing();
            assert!(model.pane_key(PaneInput::Text(")".into()), None, false));
            again(&mut model);
            let full = PaneInputSubmitError::Full;
            model.apply(Event::InputRefused(generation, full, None));
            waits_for_the_user(&mut model);
        }
    }

    #[test]
    fn a_refusal_does_not_reach_another_pane_or_runtime() {
        let (mut model, _) = refused();
        let pane = model.pane.as_mut().unwrap();
        let owner = PaneIdentity::of(pane);
        assert!(owner.is(pane));
        pane.session.session_instance_id.push('2');
        assert!(!owner.is(pane), "another runtime of the session");

        let (mut model, first) = refused();
        model.back();
        model.open_pane("pane-agent");
        let full = PaneInputSubmitError::Full;
        model.apply(Event::InputRefused(first, full, None));
        let generation = model.pane.as_ref().unwrap().generation;
        model.apply(Event::Running(generation, true));
        model.apply(Event::Input(generation, PaneInputOutcome::Enabled, None));
        assert!(model.pane_key(enter(), ENTER, false));
    }

    #[test]
    fn a_refusal_is_forgotten_with_its_pane_runtime_or_host() {
        fn read(model: &mut Model, change: fn(&mut PaneCatalog)) {
            let generation = model.next();
            model.visit_mut().unwrap().generation = generation;
            let mut catalog = crate::fixtures::catalog();
            // An answer to an earlier request says nothing.
            let mut empty = catalog.clone();
            empty.workspaces.clear();
            model.apply(Event::Catalog {
                generation: generation - 1,
                result: Ok(empty),
            });
            assert_eq!(model.unchecked.len(), 1);
            change(&mut catalog);
            let result = Ok(catalog);
            model.apply(Event::Catalog { generation, result });
        }
        type End = fn(&mut Model);
        let ends: [(End, bool); 6] = [
            (|model| read(model, |_| ()), false),
            // Another session of the same daemon.
            (
                |model| read(model, |catalog| catalog.session.session_id.push('2')),
                false,
            ),
            (
                |model| read(model, |catalog| catalog.workspaces[0].panes.clear()),
                true,
            ),
            (
                |model| {
                    read(model, |catalog| {
                        catalog.session.session_instance_id.push('2')
                    })
                },
                true,
            ),
            (
                |model| read(model, |catalog| catalog.session.daemon_id.push('2')),
                true,
            ),
            (|model| model.set_hosts(Vec::new()), true),
        ];
        for (at, (end, forgotten)) in ends.into_iter().enumerate() {
            let (mut model, generation) = refused();
            // A watch may end so although its pane lives on.
            model.apply(Event::PaneEnded(generation, Ok(())));
            assert_eq!(model.unchecked.len(), 1);
            end(&mut model);
            assert_eq!(model.unchecked.is_empty(), forgotten, "case {at}");
        }
    }

    #[test]
    fn an_unknown_delivery_outweighs_a_refusal() {
        let (mut model, generation) = refused();
        model.apply(Event::Input(generation, PaneInputOutcome::Unknown, None));
        let pane = model.pane.as_ref().unwrap();
        assert_eq!(pane.input, InputState::Blocked);
        assert_eq!(pane.message(), Some(INPUT_UNKNOWN));
    }

    #[test]
    fn a_pane_regrants_input_only_after_its_writes_settle() {
        let (mut model, generation) = typing();
        assert!(model.pane_input(PaneInput::Text("a".into())));
        model.apply(Event::Running(generation, false));
        model.apply(Event::Running(generation, true));
        assert_eq!(model.pane.as_ref().unwrap().input, InputState::Off);
        model.apply(Event::Input(generation, PaneInputOutcome::Canceled, None));
        assert_eq!(model.pane.as_ref().unwrap().input, InputState::Enabling);
        model.apply(Event::Input(generation, PaneInputOutcome::Enabled, None));
        let pane = model.pane.as_ref().unwrap();
        assert_eq!(pane.input, InputState::Enabled);
        assert_eq!(pane.message(), Some("Unsent input was discarded."));
    }

    fn watches_pane(model: &mut Model) -> bool {
        (model.take_commands().iter()).any(|command| matches!(command, Command::WatchPane { .. }))
    }

    #[test]
    fn a_backgrounded_pane_re_attaches_only_without_unconfirmed_input() {
        for unconfirmed in [false, true] {
            let (mut model, _) = typing();
            if unconfirmed {
                assert!(model.pane_input(PaneInput::Text("a".into())));
            }
            model.set_foreground(false);
            assert!(model.pane.as_ref().expect("pane").paused);
            model.take_commands();
            model.set_foreground(true);
            discovered(&mut model);
            assert_eq!(watches_pane(&mut model), !unconfirmed);
        }
    }

    #[test]
    fn a_connection_is_cancelled_as_soon_as_it_is_not_wanted() {
        type Leave = fn(&mut Model);
        let leave: [Leave; 3] = [
            |model| model.set_foreground(false),
            |model| model.toggle_connection("cli", false),
            |model| model.submit_password("other".into()),
        ];
        for leave in leave {
            let mut model = ready();
            model.toggle_connection("cli", true);
            connecting(&mut model);
            let password = |install| {
                Some(Modal::Password {
                    remote: "cli".into(),
                    install,
                    form: Occurrence::fresh(),
                })
            };
            model.modal = password(true);
            model.submit_password("fixture".into());
            let (_, cancel) = connecting(&mut model);
            assert!(!cancel.is_cancelled());
            model.modal = password(false);
            leave(&mut model);
            assert!(cancel.is_cancelled());
        }
    }

    /// A model on the read workspaces of a session, with nothing queued.
    fn workspaces() -> Model {
        let mut model = ready();
        connected(&mut model);
        model.toggle_session("cli", "s1", true);
        model.open_session("cli", "s1", None);
        let generation = model.visit().unwrap().generation;
        model.apply(Event::Catalog {
            generation,
            result: Ok(crate::fixtures::catalog()),
        });
        model.take_commands();
        model
    }

    fn chatting() -> Model {
        let mut model = workspaces();
        model.open_chat("workspace-rune");
        make_chat_live(&mut model);
        model
    }

    fn make_chat_live(model: &mut Model) {
        let list = model
            .take_commands()
            .into_iter()
            .find_map(|command| match command {
                Command::ListChannels { generation, .. } => Some(generation),
                _ => None,
            })
            .expect("read channels");
        model.apply(Event::Channels(
            list,
            Ok(ChannelPage {
                channels: crate::fixtures::channels(),
                next_after: None,
            }),
        ));
        let watch = model
            .take_commands()
            .into_iter()
            .find_map(|command| match command {
                Command::WatchChannel { generation, .. } => Some(generation),
                _ => None,
            })
            .expect("watch channel");
        catch_up(model, watch);
    }

    fn catch_up(model: &mut Model, watch: u64) {
        model.apply(Event::Channel(watch, ChannelUpdate::Current));
        for command in model.take_commands() {
            assert!(matches!(command, Command::ChannelMembers { .. }));
            for answer in crate::demo::answer(command) {
                model.apply(answer);
            }
        }
    }

    fn start_post(model: &mut Model, text: &str) -> (Occurrence, Cancellation) {
        model.with_chat(|chat, _| {
            chat.edit(text.into(), Selection::default());
            chat.send()
        });
        let commands = model.take_commands();
        let [
            Command::Post {
                request, cancel, ..
            },
        ] = commands.as_slice()
        else {
            panic!("expected one post");
        };
        (*request, cancel.clone())
    }

    fn posted(model: &mut Model, request: Occurrence, outcome: PostOutcome) {
        model.apply(Event::Posted {
            remote: "cli".into(),
            request,
            outcome,
        });
    }

    fn accepted_post() -> PostOutcome {
        PostOutcome::Accepted(Box::new(crate::fixtures::messages().remove(0)))
    }

    fn lose_chat_authority(model: &mut Model) {
        let watch = model.chat.as_ref().unwrap().watching();
        model.apply(Event::ChannelEnded(
            watch,
            Err(Fault {
                message: "remote changed".into(),
                kind: FaultKind::Authority,
            }),
        ));
    }

    fn reopen_chat(model: &mut Model) {
        model.retry("cli");
        discovered(model);
        model.open_session("cli", "s1", None);
        let generation = model.visit().unwrap().generation;
        model.apply(Event::Catalog {
            generation,
            result: Ok(crate::fixtures::catalog()),
        });
        model.open_chat("workspace-rune");
        make_chat_live(model);
    }

    #[test]
    fn an_unknown_post_stays_locked_after_cancelling_and_reopening_its_chat() {
        let mut model = chatting();
        let (request, cancel) = start_post(&mut model, "possibly sent");
        let target = ChatTarget {
            channel_id: model
                .chat
                .as_ref()
                .unwrap()
                .reader
                .selected
                .as_ref()
                .unwrap()
                .id
                .0
                .clone(),
            message_id: "message-1".into(),
            sequence: 1,
        };
        model.back();
        assert!(cancel.is_cancelled());
        model.open_chat_at("workspace-rune", Some(target));
        make_chat_live(&mut model);
        posted(
            &mut model,
            request,
            PostOutcome::Unknown("receipt lost".into()),
        );

        let chat = model.chat.as_ref().unwrap();
        assert_eq!(chat.draft().unwrap().text, "possibly sent");
        assert_eq!(chat.post_status().as_deref(), Some(POST_UNKNOWN));
        assert!(chat.can_discard());
        model.with_chat(|chat, _| chat.send());
        assert!(model.take_commands().is_empty());
        assert!(model.toast().is_none());

        model.with_chat(|chat, _| {
            chat.discard();
            Vec::new()
        });
        assert!(model.chat.as_ref().unwrap().draft().is_none());
        let (current, _) = start_post(&mut model, "a different message");
        posted(&mut model, current, accepted_post());
        let chat = model.chat.as_ref().unwrap();
        assert_eq!(chat.draft().unwrap().text, "");
        assert_eq!(model.toast().map(|(_, text)| text), Some("Message sent"));
        assert_eq!(chat.rows().count(), 0, "only the watch appends posts");
    }

    #[test]
    fn confirmed_post_refusals_do_not_look_like_ambiguous_delivery() {
        let mut model = chatting();
        let (request, _) = start_post(&mut model, "retryable");
        posted(
            &mut model,
            request,
            PostOutcome::Rejected("rejected".into()),
        );
        let chat = model.chat.as_ref().unwrap();
        assert_eq!(chat.draft().unwrap().text, "retryable");
        assert_eq!(chat.post_status().as_deref(), Some("Not sent: rejected"));
        assert!(chat.can_send() && !chat.can_discard());

        let (request, _) = start_post(&mut model, "same channel");
        posted(
            &mut model,
            request,
            PostOutcome::CannotPost("read-only".into()),
        );
        let chat = model.chat.as_ref().unwrap();
        assert!(!chat.writable());
        assert_eq!(chat.post_status().as_deref(), Some("Not sent: read-only"));
        assert!(model.remote("cli").unwrap().connected());

        let mut model = chatting();
        let (request, _) = start_post(&mut model, "lost authority");
        posted(
            &mut model,
            request,
            PostOutcome::AuthorityChanged("remote changed".into()),
        );
        assert_eq!(model.page, Page::Manage);
        assert!(model.chat.is_none());
        assert_eq!(
            failure(&model, "cli"),
            "Authority changed; review this remote before reconnecting"
        );
        assert_eq!(model.message, None);
    }

    #[test]
    fn losing_a_remote_warns_about_the_post_and_its_late_receipt_cannot_clear_a_new_draft() {
        let mut model = chatting();
        let (earlier, cancel) = start_post(&mut model, "first");
        lose_chat_authority(&mut model);
        assert!(cancel.is_cancelled());
        assert_eq!(model.page, Page::Manage);
        assert!(model.chat.is_none());
        assert!(model.message.as_ref().unwrap().0.ends_with(POST_UNKNOWN));

        reopen_chat(&mut model);
        let (current, _) = start_post(&mut model, "second");
        posted(&mut model, earlier, accepted_post());
        posted(
            &mut model,
            earlier,
            PostOutcome::AuthorityChanged("retired authority".into()),
        );
        let chat = model.chat.as_ref().unwrap();
        assert_eq!(chat.draft().unwrap().text, "second");
        assert_eq!(chat.post_status().as_deref(), Some("Sending…"));
        assert!(model.toast().is_none());
        assert!(model.remote("cli").unwrap().connected());

        posted(&mut model, current, accepted_post());
        assert_eq!(model.chat.as_ref().unwrap().draft().unwrap().text, "");
        assert_eq!(model.toast().map(|(_, text)| text), Some("Message sent"));
    }

    #[test]
    fn a_failed_manage_refresh_warns_about_an_offscreen_post_and_keeps_its_draft() {
        let mut model = ready();
        model.toggle_connection("cli", true);
        let sessions = crate::fixtures::sessions();
        let session_id = sessions[0].session_id.clone();
        let (generation, _) = connecting(&mut model);
        model.apply(Event::Discovery {
            remote: "cli".into(),
            generation,
            status: Discovery::Connected(sessions.clone()),
        });
        model.open_session("cli", &session_id, None);
        let catalog = crate::fixtures::catalog();
        model.apply(Event::Catalog {
            generation: model.visit().unwrap().generation,
            result: Ok(catalog.clone()),
        });
        model.open_chat("workspace-rune");
        make_chat_live(&mut model);
        let (request, cancel) = start_post(&mut model, "possibly sent");
        model.go_home();
        model.open_manage();
        model.apply(Event::Sessions {
            remote: "cli".into(),
            generation: model.remote("cli").unwrap().generation,
            result: Err(Fault::other("early eof")),
        });
        assert!(cancel.is_cancelled());
        let warning = &model.message.as_ref().expect("refresh failure").0;
        assert!(warning.contains("early eof") && warning.contains(POST_UNKNOWN));
        assert_eq!(
            model.toast().map(|(_, text)| text),
            Some("Post unconfirmed. Check history.")
        );

        let (generation, _) = connecting(&mut model);
        model.apply(Event::Discovery {
            remote: "cli".into(),
            generation,
            status: Discovery::Connected(sessions),
        });
        model.go_home();
        model.open_session("cli", &session_id, None);
        model.apply(Event::Catalog {
            generation: model.visit().unwrap().generation,
            result: Ok(catalog),
        });
        model.open_chat("workspace-rune");
        let commands = model.take_commands();
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, Command::Post { .. }))
        );
        let generation = (commands.into_iter())
            .find_map(|command| match command {
                Command::WatchChannel { generation, .. } => Some(generation),
                _ => None,
            })
            .expect("watch resumed");
        catch_up(&mut model, generation);
        posted(
            &mut model,
            request,
            PostOutcome::Unknown("receipt lost".into()),
        );
        let chat = model.chat.as_ref().expect("reopened chat");
        assert_eq!(chat.draft().unwrap().text, "possibly sent");
        assert_eq!(chat.post_status().as_deref(), Some(POST_UNKNOWN));
        model.with_chat(|chat, _| chat.send());
        assert!(model.take_commands().is_empty());
    }

    fn start_upload(model: &mut Model, name: &str) -> (ChannelRef, Occurrence, Cancellation) {
        let (pick, _) = model.chat.as_mut().unwrap().begin_pick().expect("pick");
        model.apply(Event::AttachmentPicked {
            request: pick,
            file: Ok(Some(UploadSource::File(FileHandle::from_bytes(
                name.to_owned(),
                *b"content",
            )))),
        });
        let commands = model.take_commands();
        let [
            Command::Upload {
                at,
                request,
                cancel,
                ..
            },
        ] = commands.as_slice()
        else {
            panic!("expected one upload");
        };
        (at.clone(), *request, cancel.clone())
    }

    fn uploaded_file(at: &ChannelRef, name: &str) -> AttachmentDescriptor {
        crate::fixtures::uploaded_file(&at.session.session_id, name)
    }

    #[test]
    fn a_late_upload_cannot_fill_the_replacement_composers_marker() {
        let mut model = chatting();
        let (at, earlier, cancel) = start_upload(&mut model, "first.txt");
        lose_chat_authority(&mut model);
        assert!(cancel.is_cancelled());
        assert_eq!(model.message, None);

        reopen_chat(&mut model);
        let (current_at, current, _) = start_upload(&mut model, "second.txt");
        let old_file = uploaded_file(&at, "first.txt");
        model.apply(Event::Uploaded {
            at: at.clone(),
            request: earlier,
            result: Ok(old_file),
        });
        model.apply(Event::Uploaded {
            at,
            request: earlier,
            result: Err(Fault {
                message: "retired authority".into(),
                kind: FaultKind::Authority,
            }),
        });
        let chat = model.chat.as_ref().unwrap();
        assert!(chat.draft().unwrap().is_uploading());
        assert!(!chat.can_send());

        let file = uploaded_file(&current_at, "second.txt");
        let expected = file.id.clone();
        model.apply(Event::Uploaded {
            at: current_at,
            request: current,
            result: Ok(file),
        });
        model.with_chat(|chat, _| chat.send());
        let commands = model.take_commands();
        assert!(matches!(commands.as_slice(), [Command::Post { post, .. }]
                if matches!(post.attachments.as_slice(), [file] if file.id == expected)));
    }

    #[test]
    fn a_creation_settles_after_the_app_came_back() {
        let unknown = || CreationOutcome::Unknown("timeout".into());
        for (outcome, settled) in [
            (
                CreationOutcome::Accepted {
                    catalog: crate::fixtures::catalog(),
                    pane_id: "pane-shell".into(),
                },
                Creation::Idle,
            ),
            (
                unknown(),
                Creation::Unknown(format!("{CREATION_UNKNOWN}\ntimeout")),
            ),
        ] {
            let mut model = workspaces();
            model.new_shell("workspace-docs");
            let created = model
                .visit()
                .unwrap()
                .creation_request
                .as_ref()
                .unwrap()
                .generation;
            model.set_foreground(false);
            model.take_commands();
            model.set_foreground(true);
            discovered(&mut model);
            let read = model.visit().unwrap().generation;
            let creates = model
                .take_commands()
                .iter()
                .any(|command| matches!(command, Command::Create { .. }));
            assert!(model.creating() && !creates);
            model.apply(Event::Created {
                generation: created,
                outcome,
            });
            // The read started before the receipt and observed an older registry revision.
            model.apply(Event::Catalog {
                generation: read,
                result: Ok(PaneCatalog {
                    revision: 0,
                    workspaces: Vec::new(),
                    ..crate::fixtures::catalog()
                }),
            });
            let visit = model.visit().unwrap();
            assert_eq!(visit.creation, settled);
            assert_eq!(visit.catalog.as_ref().unwrap().workspaces.len(), 2);
            assert_eq!(model.visit_ready(), settled == Creation::Idle);
            assert!(
                !model
                    .take_commands()
                    .iter()
                    .any(|command| matches!(command, Command::OpenSession { .. }))
            );
        }
    }

    #[test]
    fn a_creation_receipt_never_restores_an_ended_session_runtime() {
        let mut model = workspaces();
        model.new_shell("workspace-docs");
        let created = model
            .visit()
            .unwrap()
            .creation_request
            .as_ref()
            .unwrap()
            .generation;
        let mut restarted = crate::fixtures::catalog();
        restarted.session.session_instance_id = "instance-2".into();
        model.visit_mut().unwrap().catalog = Some(restarted);
        model.apply(Event::Created {
            generation: created,
            outcome: CreationOutcome::Accepted {
                catalog: crate::fixtures::catalog(),
                pane_id: "pane-docs".into(),
            },
        });
        let visit = model.visit().unwrap();
        assert_eq!(visit.info().unwrap().session_instance_id, "instance-2");
        assert_eq!(visit.creation, Creation::Idle);
    }

    #[test]
    fn only_its_own_receipt_ends_a_profile_save() {
        let mut model = ready();
        model.page = Page::Profile;
        let fields = ProfileFields {
            address: "tower.example.org",
            username: "me",
            binary: "",
            pin: "",
        };
        model.save_profile(&fields, false);
        let saved = model
            .take_commands()
            .into_iter()
            .find_map(|command| match command {
                Command::Store { generation, .. } => Some(generation),
                _ => None,
            })
            .expect("store");
        for result in [Ok(None), Err("disk full".to_owned())] {
            model.apply(Event::Stored {
                generation: saved - 1,
                result,
            });
            assert!(model.saving_profile());
            assert_eq!(model.editor.error, None);
        }
        model.apply(Event::Stored {
            generation: saved,
            result: Ok(None),
        });
        assert_eq!(model.page, Page::Manage);
        assert!(!model.editor.saving);
    }

    #[test]
    fn summaries_wait_for_their_remote_to_reconnect() {
        let summarizes = |model: &mut Model| {
            model
                .take_commands()
                .iter()
                .any(|command| matches!(command, Command::Summary { .. }))
        };
        let mut model = ready();
        connected(&mut model);
        model.toggle_session("cli", "s1", true);
        assert!(summarizes(&mut model));
        model.set_foreground(false);
        model.set_foreground(true);
        assert!(model.summary_in_flight.is_none());
        discovered(&mut model);
        assert!(summarizes(&mut model));
    }

    #[test]
    fn a_line_is_settled_by_its_own_receipt_only() {
        let (mut model, generation) = typing();
        assert!(model.pane_input(PaneInput::Text("a".into())));
        let line = model.submit_line("ls".into()).expect("sent");
        model.apply(Event::Input(generation, PaneInputOutcome::Accepted, None));
        assert!(model.take_submit_receipts().is_empty());
        assert_eq!(model.submit_line("again".into()), None);
        model.apply(Event::Input(
            generation,
            PaneInputOutcome::Accepted,
            Some(line),
        ));
        assert_eq!(model.take_submit_receipts(), [(line, SubmitFate::Accepted)]);
        assert!(model.submit_line("again".into()).is_some());
    }

    #[test]
    fn a_line_of_a_retired_watch_is_settled_without_touching_the_next() {
        for (outcome, fate) in [
            (PaneInputOutcome::Canceled, SubmitFate::NotSent),
            (
                PaneInputOutcome::TextOnly { grant_lost: true },
                SubmitFate::TextOnly,
            ),
            (PaneInputOutcome::EnterUnknown, SubmitFate::EnterUnknown),
            (PaneInputOutcome::Unknown, SubmitFate::Unknown),
        ] {
            let (mut model, retired) = typing();
            let line = model.submit_line("ls".into());
            model.set_foreground(false);
            model.take_commands();
            model.set_foreground(true);
            discovered(&mut model);
            model.resume_pane();
            let generation = model.pane.as_ref().unwrap().generation;
            model.apply(Event::Running(generation, true));
            model.apply(Event::Input(generation, PaneInputOutcome::Enabled, None));
            let next = model.submit_line("next".into());
            assert!(next.is_some());
            model.apply(Event::Input(retired, outcome, line));
            assert_eq!(model.take_submit_receipts(), [(line.unwrap(), fate)]);
            let pane = model.pane.as_ref().unwrap();
            assert_eq!((pane.submitting, pane.pending), (next, 1));
            assert_eq!(pane.input, InputState::Enabled);
        }
    }

    #[test]
    fn a_full_queue_leaves_no_line_pending() {
        let (mut model, _) = typing();
        while model.pane_input(PaneInput::Text("a".into())) {}
        assert_eq!(model.submit_line("ls".into()), None);
        assert_eq!(model.pane.as_ref().unwrap().submitting, None);
    }

    /// Open the fixture chat of a connected remote.
    fn open_fixture_chat(model: &mut Model, remote: &str) {
        let session = crate::fixtures::sessions()[0].session_id.clone();
        model.open_session(remote, &session, None);
        crate::demo::settle(model);
        model.open_chat("workspace-rune");
        crate::demo::settle(model);
        let chat = model.chat.as_ref().expect("chat");
        assert_eq!(chat.place.remote, remote);
        assert!(chat.live());
    }

    /// Bring an image of the open chat on screen, and return the attempt that loads it.
    fn show_image(model: &mut Model, key: &Key) -> u64 {
        let chat = model.chat.as_mut().expect("chat");
        let visit = chat.reader.images.visit();
        let commands = chat.image_seen(key, 0, true, visit);
        let [Command::Image { attempt, .. }] = commands.as_slice() else {
            panic!("expected one image load");
        };
        *attempt
    }

    fn hide_image(model: &mut Model, key: &Key) {
        let chat = model.chat.as_mut().expect("chat");
        let visit = chat.reader.images.visit();
        assert!(chat.image_seen(key, 0, false, visit).is_empty());
    }

    /// Finish a load with one pixel that declares `eighths` of the image budget.
    fn image_loaded(model: &mut Model, key: &Key, attempt: u64, eighths: usize) {
        let image = Raster {
            bytes: eighths * bkpr_mobile_core::chat_images::MAX_CACHE_BYTES / 8,
            ..crate::worker::raster(1, 1, vec![0; 4])
        };
        model.apply(Event::Image(key.clone(), attempt, Ok(Some(image))));
    }

    #[test]
    fn chats_of_all_remotes_share_one_image_budget() {
        let mut model = ready();
        model.apply(Event::Hosts {
            hosts: Ok(vec![fixed(), crate::fixtures::host()]),
            writable: false,
        });
        for remote in ["cli", "demo"] {
            model.toggle_connection(remote, true);
        }
        crate::demo::settle(&mut model);
        let original = Key::full("message-2", crate::fixtures::SCREENSHOT);
        let thumbnail = Key::new("message-2", crate::fixtures::SCREENSHOT, false);

        open_fixture_chat(&mut model, "cli");
        for (key, size) in [(&original, 4), (&thumbnail, 1)] {
            let attempt = show_image(&mut model, key);
            image_loaded(&mut model, key, attempt, size);
        }
        model.back();
        open_fixture_chat(&mut model, "demo");
        let kept = |model: &Model, key: &Key| model.parked["cli"].image(key).available();
        let shown = |model: &Model, key: &Key| model.chat.as_ref().unwrap().image(key);
        assert!(kept(&model, &original) && kept(&model, &thumbnail));

        // The oldest image makes room; the other remote keeps what still fits.
        let attempt = show_image(&mut model, &original);
        image_loaded(&mut model, &original, attempt, 5);
        assert!(shown(&model, &original).available());
        assert!(!kept(&model, &original));
        assert!(kept(&model, &thumbnail));

        // Images on screen in any chat count: this one would fit in the open chat alone.
        let pin = |model: &mut Model, visible: bool| {
            let images = &mut model.parked.get_mut("cli").unwrap().reader.images;
            let visit = images.visit();
            assert!(images.set_visible(&thumbnail, 0, visible, visit).is_empty());
        };
        pin(&mut model, true);
        let attempt = show_image(&mut model, &thumbnail);
        image_loaded(&mut model, &thumbnail, attempt, 3);
        assert!(shown(&model, &thumbnail).failed);
        assert!(shown(&model, &original).available());
        pin(&mut model, false);

        // The late result of a load that is no longer wanted evicts nothing.
        hide_image(&mut model, &thumbnail);
        let obsolete = show_image(&mut model, &thumbnail);
        hide_image(&mut model, &thumbnail);
        let attempt = show_image(&mut model, &thumbnail);
        image_loaded(&mut model, &thumbnail, obsolete, 3);
        assert!(shown(&model, &thumbnail).busy);
        assert!(kept(&model, &thumbnail));

        image_loaded(&mut model, &thumbnail, attempt, 3);
        assert!(shown(&model, &thumbnail).available());
        assert!(shown(&model, &original).available());
        assert!(!kept(&model, &thumbnail));
    }

    /// The IDs of a remote's sessions on Home.
    fn attached<'a>(model: &'a Model, remote: &str) -> Vec<&'a str> {
        let remote = model.remote(remote).expect("remote");
        let shown = remote.shown().into_iter();
        shown.map(|session| session.session_id.as_str()).collect()
    }

    fn discovery(remote: &str, generation: u64, status: Discovery) -> Event {
        Event::Discovery {
            remote: remote.into(),
            generation,
            status,
        }
    }

    #[test]
    fn attached_sessions_come_back_by_id_after_switching_off_and_restarting() {
        let file = HostsFile::new("picks", fixed().profile);
        file.enable(true);
        file.apply(Change::Session {
            saved: file.saved(),
            credential: key().fingerprint,
            session: "kept".into(),
            enabled: true,
        });
        let listed = || {
            Discovery::Connected(vec![
                session("other"),
                SessionEntry {
                    name: "another name".into(),
                    daemon_id: Some("another-daemon".into()),
                    ..session("kept")
                },
            ])
        };
        let id = file.load()[0].id.clone();

        let mut model = file.start();
        assert!(attached(&model, &id).is_empty(), "nothing confirmed yet");
        let (first, _) = connecting(&mut model);
        model.apply(discovery(&id, first, listed()));
        assert_eq!(attached(&model, &id), ["kept"]);

        file.enable(false);
        model.apply(file.listed());
        model.apply(discovery(&id, first, listed()));
        assert_eq!(model.remote(&id).unwrap().conn, Conn::Off);
        assert!(attached(&model, &id).is_empty());

        let mut model = file.start();
        assert_eq!(model.remote(&id).unwrap().conn, Conn::Off);
        file.enable(true);
        model.apply(file.listed());
        assert!(attached(&model, &id).is_empty(), "nothing confirmed yet");
        let (again, _) = connecting(&mut model);
        model.apply(discovery(&id, again, listed()));
        assert_eq!(attached(&model, &id), ["kept"]);
        assert_eq!(model.page, Page::Home);
    }

    #[test]
    fn another_device_key_or_profile_never_takes_over_the_old_connection() {
        type Replace = fn(&HostsFile) -> Event;
        let replacements: [Replace; 2] = [
            |_| {
                Event::Key(Ok(Some(DeviceKey {
                    fingerprint: "SHA256:another".into(),
                    public_line: None,
                })))
            },
            |file| {
                let profile = HostProfile::new("new.example.org", "me", "", PIN).unwrap();
                file.apply(Change::Replace(file.saved(), profile));
                file.listed()
            },
        ];
        for (case, replace) in replacements.into_iter().enumerate() {
            let file = HostsFile::new(&format!("replaced-{case}"), fixed().profile);
            file.enable(true);
            file.apply(Change::Session {
                saved: file.saved(),
                credential: key().fingerprint,
                session: "s1".into(),
                enabled: true,
            });
            let id = file.load()[0].id.clone();
            let mut model = file.start();
            let (generation, cancel) = connecting(&mut model);
            let replaced = replace(&file);
            model.apply(replaced);
            assert!(cancel.is_cancelled());
            let sessions = Discovery::Connected(vec![session("s1")]);
            model.apply(discovery(&id, generation, sessions));
            let remote = model.remote(&id).unwrap();
            assert!(remote.conn == Conn::Off && !remote.enabled);
            assert!(remote.sessions.is_none() && remote.picks.is_empty());
            assert!(
                !(model.take_commands().iter())
                    .any(|command| matches!(command, Command::Connect { .. }))
            );
        }
    }

    #[test]
    fn a_pane_goes_on_while_another_remote_reconnects_or_is_switched_off() {
        let (mut model, watch) = typing();
        let mut other = fixed();
        other.id = "other".into();
        model.apply(Event::Hosts {
            hosts: Ok(vec![fixed(), other]),
            writable: false,
        });
        model.toggle_connection("other", true);
        let (generation, _) = connecting(&mut model);
        type Step = Box<dyn Fn(&mut Model)>;
        let report = |status: Discovery| -> Step {
            Box::new(move |model| model.apply(discovery("other", generation, status.clone())))
        };
        let steps: [Step; 4] = [
            report(Discovery::Retrying("transport closed".into())),
            report(Discovery::Connected(vec![session("s1")])),
            report(Discovery::Failed(Fault::other("transport closed"))),
            Box::new(|model| model.toggle_connection("other", false)),
        ];
        for step in steps {
            step(&mut model);
            assert!(model.pane_input(PaneInput::Text("a".into())));
            model.apply(Event::Input(watch, PaneInputOutcome::Accepted, None));
            let pane = model.pane.as_ref().expect("pane");
            assert_eq!((pane.generation, pane.input), (watch, InputState::Enabled));
            assert_eq!(pane.message(), None);
            assert_eq!(model.page, Page::Pane);
            assert!(model.remote("cli").unwrap().connected());
            let disturbs = |command: &Command| match command {
                Command::StopPane => true,
                Command::Disconnect(id) => id == "cli",
                _ => false,
            };
            assert!(!model.take_commands().iter().any(disturbs));
        }
        assert_eq!(model.remote("other").unwrap().conn, Conn::Off);
    }

    #[test]
    fn a_session_that_refuses_its_summary_keeps_its_remote_connected() {
        let mut model = ready();
        connected(&mut model);
        model.toggle_session("cli", "s1", true);
        let summary = (model.take_commands().iter()).find_map(|command| match command {
            Command::Summary { generation, .. } => Some(*generation),
            _ => None,
        });
        model.apply(Event::Summary {
            remote: "cli".into(),
            generation: summary.expect("summary"),
            session_id: "s1".into(),
            result: Err(Fault {
                message: "session startup failed".into(),
                kind: FaultKind::Refused,
            }),
        });
        let remote = model.remote("cli").unwrap();
        assert!(remote.connected());
        assert_eq!(
            remote.summaries.get("s1"),
            Some(&Summary::Unavailable("session startup failed".into()))
        );
        assert_eq!(attached(&model, "cli"), ["s1"]);
    }

    #[test]
    fn settings_stay_open_while_the_app_is_away() {
        let mut model = ready();
        connected(&mut model);
        model.open_settings();
        // Android's permission dialog takes the foreground.
        model.set_foreground(false);
        assert_eq!(model.page, Page::Settings);
        assert!(!model.remote("cli").unwrap().connected());
        model.take_commands();
        model.set_foreground(true);
        discovered(&mut model);
        assert_eq!(model.page, Page::Settings);
        assert!(model.back());
        assert_eq!(model.page, Page::Home);
    }

    #[test]
    fn a_creation_settled_after_leaving_shows_at_the_next_visit() {
        let mut model = workspaces();
        model.new_shell("workspace-docs");
        let created = model
            .visit()
            .unwrap()
            .creation_request
            .as_ref()
            .unwrap()
            .generation;
        model.go_home();
        let mut catalog = crate::fixtures::catalog();
        catalog.revision += 1;
        let mut workspace = catalog.workspaces[0].clone();
        workspace.workspace_id = "new".into();
        catalog.workspaces.push(workspace);
        model.apply(Event::Created {
            generation: created,
            outcome: CreationOutcome::Accepted {
                catalog,
                pane_id: "pane-docs".into(),
            },
        });
        assert_eq!(model.page, Page::Home);
        model.open_session("cli", "s1", None);
        let visit = model.visit().unwrap();
        assert_eq!(visit.creation, Creation::Idle);
        let workspaces = &visit.catalog.as_ref().unwrap().workspaces;
        assert_eq!(workspaces.last().unwrap().workspace_id, "new");
    }

    /// An opened pane that runs and waits for its input grant.
    fn enabling() -> (Model, u64) {
        let mut model = workspaces();
        model.open_pane("pane-shell");
        let watch = model.pane.as_ref().unwrap().generation;
        model.apply(Event::Running(watch, true));
        assert_eq!(model.pane.as_ref().unwrap().input, InputState::Enabling);
        model.take_commands();
        (model, watch)
    }

    #[test]
    fn a_grant_that_comes_after_leaving_the_app_enables_nothing() {
        let (mut model, watch) = enabling();
        let late = |model: &mut Model| {
            model.apply(Event::Input(watch, PaneInputOutcome::Enabled, None));
        };
        model.set_foreground(false);
        late(&mut model);
        assert_eq!(model.pane.as_ref().unwrap().input, InputState::Off);
        model.take_commands();

        model.set_foreground(true);
        discovered(&mut model);
        let watch = model.pane.as_ref().unwrap().generation;
        model.apply(Event::Running(watch, true));
        late(&mut model);
        assert_eq!(model.pane.as_ref().unwrap().input, InputState::Enabling);
        assert!(!model.pane_input(PaneInput::Text("early".into())));
        model.apply(Event::Input(watch, PaneInputOutcome::Enabled, None));
        assert!(model.pane_input(PaneInput::Text("a".into())));
    }

    #[test]
    fn input_before_its_grant_is_reported_and_never_queued() {
        let (mut model, watch) = enabling();
        assert!(!model.pane_input(PaneInput::Text("early".into())));
        assert_eq!(model.submit_line("early".into()), None);
        let pane = model.pane.as_ref().unwrap();
        assert_eq!((pane.pending, pane.submitting), (0, None));
        assert_eq!(pane.message(), Some(INPUT_NOT_READY));
        model.apply(Event::Input(watch, PaneInputOutcome::Enabled, None));
        assert!(model.take_commands().is_empty());
    }

    #[test]
    fn a_key_without_terminal_input_keeps_the_grant() {
        let (mut model, watch) = typing();
        assert!(model.pane_input(PaneInput::Text("a".into())));
        model.apply(Event::Input(watch, PaneInputOutcome::NoBytes, None));
        let pane = model.pane.as_ref().unwrap();
        assert_eq!((pane.pending, pane.input), (0, InputState::Enabled));
        assert_eq!(pane.message(), Some("This key produced no terminal input."));
        assert!(model.pane_input(PaneInput::Text("b".into())));
    }

    #[test]
    fn unconfirmed_input_stays_blocked_and_reported_after_older_receipts() {
        for (outcome, notice) in [
            (PaneInputOutcome::Unknown, INPUT_UNKNOWN),
            (PaneInputOutcome::EnterUnknown, ENTER_UNKNOWN),
        ] {
            let (mut model, watch) = typing();
            for text in ["a", "b"] {
                assert!(model.pane_input(PaneInput::Text(text.into())));
            }
            model.take_commands();
            model.apply(Event::Input(watch, outcome, None));
            model.apply(Event::Input(watch, PaneInputOutcome::Canceled, None));
            let pane = model.pane.as_ref().unwrap();
            assert_eq!((pane.pending, pane.input), (0, InputState::Blocked));
            assert_eq!(pane.message(), Some(notice));
            assert!(!model.pane_input(PaneInput::Text("c".into())));
            assert!(model.take_commands().is_empty(), "asked for another grant");
        }
    }

    #[test]
    fn only_a_scene_shown_by_its_own_watch_is_acknowledged() {
        use bkpr_protocol::scene_wire;
        use tokio::sync::oneshot;
        // The scene says it is `revision`, and the transport that it is `announced`.
        let scene = |revision: u64, announced: u64| {
            let frame = crate::fixtures::terminal_frame();
            let bytes = scene_wire::encode(&frame, revision, None, revision, &[]).unwrap();
            let (projected, receipt) = oneshot::channel();
            let scene = PaneScene {
                revision: announced,
                scene: scene_wire::decode(&bytes).unwrap(),
                projected,
            };
            (scene, receipt)
        };
        let (mut model, watch) = typing();
        let (shown, mut receipt) = scene(1, 1);
        model.apply(Event::Scene(watch, shown));
        assert_eq!(receipt.try_recv(), Ok(()));

        let closed = Err(oneshot::error::TryRecvError::Closed);
        let (refused, mut receipt) = scene(2, 3);
        model.apply(Event::Scene(watch, refused));
        assert_eq!(receipt.try_recv(), closed);

        model.set_foreground(false);
        let (late, mut receipt) = scene(2, 2);
        model.apply(Event::Scene(watch, late));
        assert_eq!(receipt.try_recv(), closed);
        let pane = model.pane.as_ref().unwrap();
        assert_eq!(pane.terminal.revision(), 1);
    }

    #[test]
    fn a_paused_usage_watch_changes_nothing_and_a_withdrawal_leaves_no_accounts() {
        use bkpr_protocol::usage::UsageVersionRequirement;
        // A harness too old to report, which has no account to show.
        let outdated = |minimum: &str| {
            let mut view = crate::fixtures::usage(crate::chat::now_ms());
            let source = Arc::make_mut(&mut Arc::make_mut(&mut view.sources)[0]);
            source.report.accounts.clear();
            source.report.version_requirement = Some(UsageVersionRequirement {
                actual_version: None,
                minimum_version: minimum.into(),
            });
            view.accounts.clear();
            view.providers.clear();
            view.focus[0].clear();
            view
        };
        let usage = |model: &Model| {
            let usage = &model.visit().unwrap().usage;
            let shown = usage.projection.as_ref().expect("projection");
            let messages = shown.requirements.iter().map(|row| row.message.clone());
            let messages: Vec<String> = messages.collect();
            (shown.accounts.len(), messages, usage.current)
        };
        let mut model = workspaces();
        model.receive_usage(crate::fixtures::usage(crate::chat::now_ms()));
        assert_eq!(usage(&model).0, 1);
        model.receive_usage(UsageView::default());
        assert_eq!(usage(&model), (0, Vec::new(), true));

        model.receive_usage(outdated("2.0.0"));
        let (accounts, messages, _) = usage(&model);
        assert_eq!((accounts, messages.len()), (0, 1));
        assert!(messages[0].contains("2.0.0"));
        model.receive_usage(UsageView::default());
        assert_eq!(usage(&model), (0, Vec::new(), true));

        model.receive_usage(outdated("2.0.0"));
        let watch = model.visit().unwrap().usage.generation;
        model.set_foreground(false);
        model.apply(Event::Usage {
            generation: watch,
            result: Ok(outdated("3.0.0")),
        });
        let (_, messages, current) = usage(&model);
        assert!(messages[0].contains("2.0.0"));
        assert!(!current);
    }

    /// Two saved remotes that are connected, each with its session "s1" attached, and their IDs.
    fn two_remotes(name: &str) -> (HostsFile, Model, [String; 2]) {
        let file = HostsFile::new(name, fixed().profile);
        let other = HostProfile::new("other.example.org", "me", "", PIN).unwrap();
        file.apply(Change::Add(other));
        for index in 0..2 {
            let saved = || file.load()[index].saved.clone().unwrap();
            file.apply(Change::Enable {
                saved: saved(),
                credential: key().fingerprint,
                enabled: true,
            });
            file.apply(Change::Session {
                saved: saved(),
                credential: key().fingerprint,
                session: "s1".into(),
                enabled: true,
            });
        }
        let mut model = file.start();
        let mut remotes = Vec::new();
        for command in model.take_commands() {
            if let Command::Connect {
                host, generation, ..
            } = command
            {
                let sessions = Discovery::Connected(vec![session("s1")]);
                model.apply(discovery(&host.id, generation, sessions));
                remotes.push(host.id.clone());
            }
        }
        model.take_commands();
        let remotes = remotes.try_into().expect("two connections");
        (file, model, remotes)
    }

    /// Answer the read of the open session's workspaces, the first of which is called `name`.
    fn read_workspaces(model: &mut Model, name: &str) {
        let mut catalog = crate::fixtures::catalog();
        catalog.workspaces[0].workspace_name = name.into();
        let generation = model.visit().unwrap().generation;
        model.apply(Event::Catalog {
            generation,
            result: Ok(catalog),
        });
    }

    #[test]
    fn a_reopened_session_shows_its_own_workspaces_until_they_are_read_again() {
        let (_file, mut model, [one, two]) = two_remotes("kept-workspaces");
        let shown = |model: &Model| {
            let visit = model.visit().unwrap();
            let catalog = visit.catalog.as_ref();
            (
                catalog.map(|catalog| catalog.workspaces[0].workspace_name.clone()),
                model.overview_status(visit).map(str::to_owned),
            )
        };
        let refreshing = Some("Refreshing workspaces…".to_owned());
        // Both sessions have the same name and ID.
        for (remote, name) in [(&one, "atlas"), (&two, "birch")] {
            model.open_session(remote, "s1", None);
            assert_eq!(shown(&model), (None, None), "{name}");
            assert!(model.visit().unwrap().refreshing);
            read_workspaces(&mut model, name);
            assert_eq!(shown(&model), (Some(name.into()), None));
            model.back();
        }
        for (remote, name) in [(&one, "atlas"), (&two, "birch")] {
            model.open_session(remote, "s1", None);
            assert_eq!(shown(&model), (Some(name.into()), refreshing.clone()));
            read_workspaces(&mut model, "renamed");
            assert_eq!(shown(&model), (Some("renamed".into()), None));
            model.back();
        }
    }

    #[test]
    fn a_workspace_survives_loss_and_revisit_without_replaying_offline_taps() {
        let mut model = workspaces();
        let coverage = || crate::fixtures::usage(crate::chat::now_ms());
        model.receive_usage(coverage());
        let old_usage = model.visit().unwrap().usage.generation;
        let old_summary = model.summary_in_flight.as_ref().unwrap().2;
        model.apply(Event::Summary {
            remote: "cli".into(),
            generation: old_summary,
            session_id: "s1".into(),
            result: Ok(crate::fixtures::catalog()),
        });
        let summary = model.remote("cli").unwrap().summaries["s1"].clone();
        model.toggle_workspace("workspace-rune");
        model.visit_mut().unwrap().scroll = 95.0;
        model.back();
        model.open_session("cli", "s1", None);
        let old_catalog = model.visit().unwrap().generation;
        let old_summary = model.summary_in_flight.as_ref().unwrap().2;
        model.take_commands();
        model.apply(Event::Catalog {
            generation: old_catalog,
            result: Err(Fault::other("connection dropped")),
        });

        let kept = |model: &Model| {
            assert_eq!(model.page, Page::Workspaces);
            let visit = model.visit().unwrap();
            assert!(visit.catalog.is_some());
            assert!(visit.expanded.contains("workspace-rune"));
            assert_eq!(visit.scroll, 95.0);
            assert!(visit.usage.projection.is_some());
            assert!(!visit.usage.current);
        };
        kept(&model);
        let (reconnecting, _) = connecting(&mut model);
        assert!(model.remote_offline("cli"));
        assert_eq!(model.remote("cli").unwrap().summaries["s1"], summary);

        model.back();
        assert_eq!(attached(&model, "cli"), ["s1"]);
        model.open_manage();
        assert!(model.remote_offline("cli"));
        assert!(
            model
                .remote("cli")
                .unwrap()
                .sessions
                .as_ref()
                .unwrap()
                .len()
                > 1
        );
        model.toggle_session("cli", "s2", true);
        model.back();
        model.open_session("cli", "s1", None);
        kept(&model);
        assert_eq!(attached(&model, "cli"), ["s1"]);
        model.apply(Event::Summary {
            remote: "cli".into(),
            generation: old_summary,
            session_id: "s1".into(),
            result: Ok(PaneCatalog {
                workspaces: Vec::new(),
                ..crate::fixtures::catalog()
            }),
        });
        model.apply(Event::Usage {
            generation: old_usage,
            result: Ok(UsageView::default()),
        });
        assert_eq!(model.remote("cli").unwrap().summaries["s1"], summary);

        model.apply(discovery(
            "cli",
            reconnecting,
            Discovery::Failed(Fault::other("still offline")),
        ));
        kept(&model);
        assert!(model.remote_offline("cli"));
        model.retry("cli");
        let (retried, _) = connecting(&mut model);
        model.apply(discovery(
            "cli",
            retried,
            Discovery::Connected(vec![session("s1")]),
        ));
        let commands = model.take_commands();
        let reads: Vec<_> = commands
            .iter()
            .filter_map(|command| match command {
                Command::OpenSession { generation, .. } => Some(*generation),
                _ => None,
            })
            .collect();
        let [fresh] = reads[..] else {
            panic!("expected one catalog read, got {reads:?}")
        };
        model.back();
        model.open_session("cli", "s1", None);
        model.open_pane("pane-shell");
        model.open_chat("workspace-rune");
        model.new_shell("workspace-rune");
        model.open_new_workspace();
        assert!(model.modal.is_none());
        assert!(!model.take_commands().iter().any(|command| matches!(
            command,
            Command::OpenSession { .. }
                | Command::WatchUsage { .. }
                | Command::WatchPane { .. }
                | Command::ListChannels { .. }
                | Command::Create { .. }
        )));
        model.apply(Event::Catalog {
            generation: old_catalog,
            result: Ok(crate::fixtures::catalog()),
        });
        assert!(!model.visit_ready());
        kept(&model);

        model.apply(Event::Catalog {
            generation: fresh,
            result: Ok(crate::fixtures::catalog()),
        });
        assert!(model.visit_ready());
        let commands = model.take_commands();
        assert!(
            commands
                .iter()
                .any(|command| matches!(command, Command::WatchUsage { .. }))
        );
        assert!(!commands.iter().any(|command| matches!(
            command,
            Command::WatchPane { .. } | Command::ListChannels { .. } | Command::Create { .. }
        )));
        model.open_pane("pane-shell");
        assert!(watches_pane(&mut model));
    }

    #[test]
    fn home_chat_shortcut_uses_the_selected_session_runtime_and_resumes_it() {
        let remote_id = crate::demo::HOST;
        let mut model = crate::demo::model();
        let first = crate::fixtures::catalog().session;
        let second = SessionInfo {
            name: "nested/dev".into(),
            session_id: "nested".into(),
            session_instance_id: "instance-2".into(),
            ..first.clone()
        };
        let workspace = "workspace-rune";
        let remote = model.remote_mut(remote_id).unwrap();
        remote.sessions.as_mut().unwrap().push(SessionEntry {
            name: second.name.clone(),
            session_id: second.session_id.clone(),
            daemon_id: Some(second.daemon_id.clone()),
            running: true,
        });
        remote.picks.push(second.session_id.clone());
        remote.summaries.insert(
            second.session_id.clone(),
            Summary::Ready {
                connection: remote.connection,
                session: second.clone(),
                workspaces: vec![(workspace.into(), "rune".into(), 1)],
            },
        );

        for session in [first, second.clone()] {
            model.open_home_chat(remote_id, &session.session_id, "stale-instance", workspace);
            assert_eq!(model.page, Page::Home);
            assert!(model.take_commands().is_empty());

            model.open_home_chat(
                remote_id,
                &session.session_id,
                &session.session_instance_id,
                workspace,
            );
            let commands = model.take_commands();
            assert!(matches!(
                commands.as_slice(),
                [Command::ListChannels { remote, session: exact, workspace: id, .. }]
                    if remote == remote_id && exact == &session && id == workspace
            ));
            for event in commands.into_iter().flat_map(crate::demo::answer) {
                model.apply(event);
            }
            assert!(matches!(
                model.take_commands().as_slice(),
                [Command::WatchChannel { at, .. }, ..] if at.session == session
            ));
            if session != second {
                assert!(model.back());
                assert_eq!(model.page, Page::Home);
                model.take_commands();
            }
        }

        let reconnect = |model: &mut Model| {
            model.set_foreground(false);
            model.take_commands();
            model.set_foreground(true);
            let generation = model
                .take_commands()
                .into_iter()
                .find_map(|command| match command {
                    Command::Connect { generation, .. } => Some(generation),
                    _ => None,
                })
                .expect("reconnect");
            let sessions = model.remote(remote_id).unwrap().sessions.clone().unwrap();
            model.apply(discovery(
                remote_id,
                generation,
                Discovery::Connected(sessions),
            ));
        };
        reconnect(&mut model);
        assert!(model.take_commands().iter().any(|command| matches!(
            command,
            Command::WatchChannel { at, .. } if at.session == second
        )));
        assert!(model.back());
        assert_eq!(model.page, Page::Home);

        reconnect(&mut model);
        model.take_commands();
        model.open_home_chat(
            remote_id,
            &second.session_id,
            &second.session_instance_id,
            workspace,
        );
        assert_eq!(model.page, Page::Home);
        assert!(model.take_commands().is_empty());
    }

    #[test]
    fn cached_metadata_does_not_follow_a_replaced_or_disabled_authority() {
        let pin_changed = |model: &mut Model| {
            let mut host = fixed();
            host.profile = HostProfile::new("new.example.org", "other", "", PIN).unwrap();
            model.apply(Event::Hosts {
                hosts: Ok(vec![host]),
                writable: false,
            });
        };
        let removed = |model: &mut Model| {
            model.apply(Event::Hosts {
                hosts: Ok(vec![]),
                writable: false,
            })
        };
        let key_changed = |model: &mut Model| {
            model.apply(Event::Key(Ok(Some(DeviceKey {
                fingerprint: "replacement key".into(),
                ..key()
            }))))
        };
        let disabled = |model: &mut Model| model.toggle_connection("cli", false);
        for change in [
            pin_changed as fn(&mut Model),
            removed,
            key_changed,
            disabled,
        ] {
            let mut model = workspaces();
            model.set_foreground(false);
            change(&mut model);
            assert!(model.visit().is_none());
            assert!(!model.remote_offline("cli"));
            assert!(
                model
                    .remote("cli")
                    .is_none_or(|remote| remote.sessions.is_none() && remote.summaries.is_empty())
            );
        }
    }

    #[test]
    fn deleting_a_connected_remote_leaves_the_other_usable() {
        let (file, mut model, [deleted, kept]) = two_remotes("deleted");
        let (deleted, kept) = (deleted.as_str(), kept.as_str());
        model.open_manage();
        model.take_commands();

        model.delete_remote(deleted);
        let mut commands = model.take_commands();
        let store = commands
            .iter()
            .position(|c| matches!(c, Command::Store { .. }));
        let Command::Store { generation, change } = commands.remove(store.expect("store")) else {
            unreachable!()
        };
        file.apply(change);
        model.apply(Event::Stored {
            generation,
            result: Ok(None),
        });
        model.apply(file.listed());
        commands.extend(model.take_commands());
        let ended: Vec<&str> = (commands.iter())
            .filter_map(|command| match command {
                Command::Disconnect(id) => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ended, [deleted]);
        assert!(model.remote(deleted).is_none());
        assert!(model.remote(kept).unwrap().connected());
        assert_eq!(attached(&model, kept), ["s1"]);

        model.open_session(kept, "s1", None);
        let generation = model.visit().unwrap().generation;
        model.apply(Event::Catalog {
            generation,
            result: Ok(crate::fixtures::catalog()),
        });
        model.open_pane("pane-shell");
        let watch = model.pane.as_ref().unwrap().generation;
        assert!(
            model.take_commands().iter().any(
                |command| matches!(command, Command::WatchPane { remote, .. } if remote == kept)
            )
        );
        model.apply(Event::Running(watch, true));
        model.apply(Event::Input(watch, PaneInputOutcome::Enabled, None));
        assert!(model.pane_input(PaneInput::Text("a".into())));
    }

    /// Whatever a lost connection left unconfirmed, the pane opened after reconnecting is only sent
    /// what is typed there.
    #[test]
    fn input_left_unconfirmed_is_not_sent_again_after_reconnecting() {
        fn inputs(commands: &[Command]) -> usize {
            let inputs = commands.iter();
            inputs
                .filter(|command| matches!(command, Command::PaneInput { .. }))
                .count()
        }
        type Leave = fn(&mut Model, u64);
        let cases: [(Leave, &str); 3] = [
            (
                |model, _| assert!(model.pane_input(PaneInput::Text("a".into()))),
                QUEUED_INPUT_UNKNOWN,
            ),
            (
                |model, _| assert!(model.submit_line("ls".into()).is_some()),
                QUEUED_INPUT_UNKNOWN,
            ),
            (
                |model, watch| {
                    let line = model.submit_line("ls".into());
                    let unknown = PaneInputOutcome::EnterUnknown;
                    model.apply(Event::Input(watch, unknown, line));
                },
                ENTER_UNKNOWN,
            ),
        ];
        for (leave, warning) in cases {
            let (mut model, watch) = typing();
            model.take_commands();
            leave(&mut model, watch);
            assert_eq!(inputs(&model.take_commands()), 1);
            let lost = Err(Fault::other("early eof"));
            model.apply(Event::PaneEnded(watch, lost));
            assert!(model.pane.is_none());
            let message = &model.message.as_ref().expect("a warning").0;
            assert!(message.contains(warning), "{message}");

            let mut commands = model.take_commands();
            let connect = commands.iter().find_map(|command| match command {
                Command::Connect { generation, .. } => Some(*generation),
                _ => None,
            });
            let sessions = Discovery::Connected(vec![session("s1")]);
            model.apply(discovery("cli", connect.expect("connect"), sessions));
            model.open_session("cli", "s1", None);
            let generation = model.visit().unwrap().generation;
            model.apply(Event::Catalog {
                generation,
                result: Ok(crate::fixtures::catalog()),
            });
            model.open_pane("pane-shell");
            let again = model.pane.as_ref().unwrap().generation;
            assert_ne!(again, watch);
            model.apply(Event::Running(again, true));
            model.apply(Event::Input(again, PaneInputOutcome::Enabled, None));
            commands.extend(model.take_commands());
            // The request for the grant is input too, but carries nothing.
            let sent = commands.iter().filter(|command| match command {
                Command::PaneInput { input, .. } => !matches!(input, PaneInput::Enable),
                _ => false,
            });
            assert_eq!(sent.count(), 0);
            assert!(model.pane_input(PaneInput::Text("b".into())));
            assert_eq!(inputs(&model.take_commands()), 1);
        }
    }
}
