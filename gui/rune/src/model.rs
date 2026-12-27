//! Navigation and data state for the Rune client, independent of any widget.
//!
//! The flow follows the production Slint mobile app (`gui/ui/mobile.slint` with
//! `gui/foreground-runtime`): Sessions home → Manage sessions / Settings / SSH host profile, and
//! Sessions → Workspaces → Pane or Chat. The model never performs I/O. Intents queue
//! [`Command`]s for the host, and results return as [`Event`]s tagged with the generation that
//! requested them, so a late result for an abandoned screen never overwrites the current one.

use crate::appearance::{self, GlassPreference, RANGES};
use crate::chat::{Chat, Place};
use crate::consent::{Clipboard, ClipboardAnswer, Notice};
use crate::hosts::{Change, HostEntry};
use crate::identity::DeviceKey;
use crate::notifications::Push;
use crate::terminal::TerminalScreen;
use bkpr_foreground_transport::{
    AttachmentDescriptor, ChannelEntry, ChannelId, ChannelPage, ChannelUpdate, ClipboardPending,
    ConsentAccess, CreationOutcome, Endpoint, HistoryBound, HistoryPage, HostProfile, PaneCatalog,
    PaneInput, PaneInputOutcome, PaneInputSubmitError, PaneScene, PostOutcome, RoleApproval,
    SessionEntry, SessionInfo, Size, SshAddress, UsageThresholds, UsageView,
};
use bkpr_mobile_core::chat_draft::{Composer, PostRequest};
use bkpr_mobile_core::chat_images::{Cancellation, Key, LoadError, Raster};
use bkpr_mobile_core::chat_reader::ChatTarget;
use bkpr_mobile_core::push::{Completion, Job};
use bkpr_mobile_core::usage::{UsageProjection, usage_projection};
use rune::{FileHandle, Pixels};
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

/// Why a remote operation failed, keeping the distinctions the flow acts on.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FaultKind {
    /// Any other failure; discovery retries these with backoff.
    Other,
    /// The helper refused the session; the remote stays connected.
    Refused,
    /// Authority changed; the remote is retired and must be reviewed.
    Authority,
    /// The server offers SSH password authentication for this account.
    Password,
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
    /// Stop the channel watch.
    StopChat,
    /// Upload one file into a draft.
    Upload {
        /// The draft's channel.
        at: ChannelRef,
        /// Upload identity in the draft.
        id: u64,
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
        /// Exact body and uploaded files.
        post: PostRequest,
        /// Set when the chat is left; delivery after dispatch is then unknown.
        cancel: Cancellation,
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
    /// Run one pairing or notification job, replacing any earlier one.
    Push(Job),
    /// Withdraw the running notification job.
    StopPush,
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
            Self::StopChat => "stop chat".into(),
            Self::Upload { at, .. } => format!("upload to {}", at.channel.id.0),
            Self::PickAttachment { .. } => "pick a document".into(),
            Self::Post { at, post, .. } => format!(
                "post to {} with {} files",
                at.channel.id.0,
                post.attachments.len()
            ),
            Self::Image { key, .. } if key.full => format!("open image {}", key.attachment),
            Self::Image { key, .. } => format!("preview {}", key.attachment),
            Self::Save { key, .. } => format!("save {}", key.attachment),
            Self::ConfigureDownloads { system: true } => "use the system downloads".into(),
            Self::ConfigureDownloads { system: false } => "choose a download folder".into(),
            Self::Clipboard {
                pending, approve, ..
            } => format!("answer clipboard request {} {approve}", pending.request_id),
            Self::Push(_) => "notification job".into(),
            Self::StopPush => "stop notification job".into(),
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
    Key(Result<Option<DeviceKey>, String>),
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
    /// The channel watch ended.
    ChannelEnded(u64, Result<(), Fault>),
    /// A history page was read.
    History(u64, Result<HistoryPage, Fault>),
    /// A draft file finished uploading.
    Uploaded {
        /// The draft's channel.
        at: ChannelRef,
        /// Upload identity in the draft.
        id: u64,
        /// The stored attachment.
        result: Result<AttachmentDescriptor, Fault>,
    },
    /// Outcome of the post attempt of a remote.
    Posted {
        /// Remote ID.
        remote: String,
        /// Delivery outcome.
        outcome: PostOutcome,
    },
    /// An image attempt finished; `None` when the attachment has no thumbnail.
    Image(Key, u64, Result<Option<Raster<Pixels>>, LoadError>),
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
        /// Every pending approval.
        approvals: Vec<RoleApproval>,
    },
    /// The approval watch of one session ended by itself.
    ApprovalsEnded {
        /// Remote ID.
        remote: String,
        /// Session ID.
        session_id: String,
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
    /// A notification job finished, or `None` when it could not be performed.
    Push(Option<Completion>),
    /// The device's push connector changed.
    PushChanged,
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

/// Connection state of one remote (Slint `RemoteConnection`).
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
    /// Workspace names with their pane counts.
    Ready(Vec<(String, String, usize)>),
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
    /// Listed sessions, kept while refreshing.
    pub sessions: Option<Vec<SessionEntry>>,
    /// Home card summaries by session ID.
    pub summaries: BTreeMap<String, Summary>,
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
            (_, Some(previous)) if host.saved.is_none() => {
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
            summaries: BTreeMap::new(),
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

    /// Whether this remote's sessions are listed.
    pub fn connected(&self) -> bool {
        self.conn == Conn::Connected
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

    /// Attached running sessions, in listing order.
    pub fn shown(&self) -> Vec<&SessionEntry> {
        self.sessions
            .iter()
            .flatten()
            .filter(|session| session.running && self.picks.contains(&session.session_id))
            .collect()
    }
}

const CREATION_UNKNOWN: &str =
    "Creation unconfirmed. Reopen this session to check before trying again.";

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

    /// The notice above the tiles, as production words it.
    pub fn notice(&self) -> String {
        match (&self.projection, &self.error) {
            (Some(_), Some(error)) => format!("Cached observations · {error}"),
            (None, Some(error)) => error.clone(),
            (Some(projection), None) if self.current => if projection.accounts.is_empty() {
                "No usage reported by native harnesses"
            } else {
                ""
            }
            .into(),
            (Some(_), None) => "Cached observations · refreshing".into(),
            (None, None) => "Reading usage observations…".into(),
        }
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
    /// Shell or workspace creation.
    pub creation: Creation,
    /// The creation whose receipt is awaited, whatever is read meanwhile.
    creation_request: Option<u64>,
    /// Provider usage.
    pub usage: Usage,
    /// This visit, from opening the session until opening it again.
    pub occurrence: Occurrence,
    /// How far its overview is scrolled, in points.
    pub scroll: f32,
    generation: u64,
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
        }
    }

    /// Show `catalog`, without the usage of another session runtime. Returns whether usage has to
    /// be watched anew: a watch opens its session by name, so a renamed one needs that too.
    pub(crate) fn show_catalog(&mut self, catalog: PaneCatalog) -> bool {
        let session = &catalog.session;
        let same_runtime = self.info().is_some_and(|shown| {
            shown.session_id == session.session_id
                && shown.daemon_id == session.daemon_id
                && shown.session_instance_id == session.session_instance_id
        });
        let watch = self.info() != Some(session);
        if !same_runtime {
            self.usage = Usage::default();
        }
        self.catalog = Some(catalog);
        watch
    }

    /// Ignore the catalog read in flight, which may predate the latest creation.
    fn supersede_read(&mut self) {
        self.generation = 0;
        if std::mem::take(&mut self.refreshing) {
            self.status = None;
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
    /// An ambiguous or refused outcome blocks this attachment; nothing is replayed.
    Blocked,
}

const INPUT_UNKNOWN: &str = "Input delivery is unknown. Nothing was retried.";
const ENTER_UNKNOWN: &str = "Text was queued, but Enter delivery is unknown. Nothing was retried.";
const SUBMIT_PENDING: &str = "A terminal submission is still pending.";
const INPUT_NOT_READY: &str = "Input is not ready. This input was not sent.";
const INPUT_FULL: &str = "Input queue is full. This input was not sent.";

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
            return Some("Some queued input was not confirmed. Nothing was retried.");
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

    /// The line to show about this pane: what became of its input, else its progress.
    pub fn message(&self) -> Option<&str> {
        self.notice.or(self.status.as_deref())
    }

    fn delivery_unknown(&self) -> bool {
        matches!(self.notice, Some(INPUT_UNKNOWN | ENTER_UNKNOWN))
    }

    /// Replace the input notice, unless it already reports an unknown delivery.
    fn warn(&mut self, notice: &'static str) {
        if !self.delivery_unknown() {
            self.notice = Some(notice);
        }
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
            | Self::ReplaceProfile { form } => *form,
        }
    }

    /// Whether `other` is this dialog, whatever the user or a refusal changed in it.
    pub fn same_form(&self, other: &Self) -> bool {
        self.form() == other.form()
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

/// Number of retained session visits per app, as production keeps.
const RETAINED_VISITS: usize = 4;

/// What the user does first without a device key.
const KEY_NEEDED: &str = "Create a device key, then authorize its public key on your SSH host.";

/// All presentation-independent state of the client.
pub struct Model {
    /// The device SSH identity.
    pub key: Load<Option<DeviceKey>>,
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
    /// Manage page receipt or error.
    pub message: Option<(String, bool)>,
    /// Manage refresh status.
    pub manage_status: Option<String>,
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
    /// Transient notice, such as "Message sent".
    pub toast: Option<String>,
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
    approval_watches: BTreeSet<(String, String)>,
    /// Ends the connection of each remote, with any credential typed for it.
    connections: BTreeMap<String, Cancellation>,
    submit_receipts: Vec<(Occurrence, SubmitFate)>,
    refreshing: BTreeMap<String, u64>,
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
            can_create_key: false,
            key_busy: false,
            confirm_forget: false,
            remotes: Vec::new(),
            hosts_loaded: false,
            can_save: false,
            confirm_delete: None,
            message: None,
            manage_status: None,
            page: Page::Home,
            modal: None,
            editor: Editor::default(),
            visits: VecDeque::new(),
            pane: None,
            chat: None,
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
            approval_watches: BTreeSet::new(),
            connections: BTreeMap::new(),
            submit_receipts: Vec::new(),
            refreshing: BTreeMap::new(),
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
        self.key = Load::Loading;
        self.send(Command::LoadSetup);
    }

    /// Create the device identity, or reload it after an error.
    pub fn manage_key(&mut self) {
        if self.key_busy {
            return;
        }
        if matches!(self.key, Load::Failed(_)) {
            self.key_busy = true;
            self.send(Command::LoadSetup);
        } else if self.can_create_key && matches!(self.key, Load::Ready(None)) {
            self.key_busy = true;
            self.send(Command::CreateKey);
        }
    }

    /// Open or close the key deletion confirmation.
    pub fn toggle_forget(&mut self, open: bool) {
        self.confirm_forget = open;
    }

    /// Delete the device key after confirmation; refused while a remote is active.
    pub fn forget_key(&mut self) {
        if self.active() || self.key_busy {
            return;
        }
        self.confirm_forget = false;
        self.key_busy = true;
        self.send(Command::ForgetKey);
    }

    // ---- navigation -----------------------------------------------------------------------

    /// Open Manage sessions and refresh every connected remote's sessions.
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
            .filter(|remote| remote.connected())
            .map(|remote| remote.id().to_owned())
            .collect();
        if !connected.is_empty() {
            self.manage_status = Some("Refreshing sessions…".into());
        }
        for remote in connected {
            let generation = self.next();
            if let Some(entry) = self.remote_mut(&remote) {
                entry.generation = generation;
            }
            self.refreshing.insert(remote.clone(), generation);
            self.send(Command::ListSessions { remote, generation });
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

    /// Navigate one level up, stopping work that belongs to the page being left. Returns
    /// whether anything happened.
    pub fn back(&mut self) -> bool {
        if self.creating() || self.saving_profile() {
            return true;
        }
        if self.modal.take().is_some() {
            return true;
        }
        if self.page == Page::Home {
            return false;
        }
        self.leave_page();
        match self.page {
            Page::Profile => self.page = Page::Manage,
            Page::Pane | Page::Chat => {
                self.page = Page::Workspaces;
                self.start_usage();
            }
            _ => self.arrive_home(),
        }
        true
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
        self.end_alert_visits();
        self.reset_summaries();
        self.pump();
    }

    /// Stop the work that belongs to the presented page.
    fn leave_page(&mut self) {
        match self.page {
            Page::Home => {}
            Page::Settings => self.push.close(),
            Page::Manage => {
                if !self.refreshing.is_empty() {
                    self.manage_status = Some("Showing cached sessions".into());
                }
                self.refreshing.clear();
                self.confirm_delete = None;
                self.confirm_forget = false;
            }
            Page::Profile => self.editor = Editor::default(),
            Page::Workspaces => {
                if let Some(visit) = self.visit_mut() {
                    visit.refreshing = false;
                    visit.usage.generation = 0;
                    visit.generation = 0;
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
            self.toast = Some(notice.into());
        }
        if pane.input == InputState::Enabled {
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
        let previous = std::mem::take(&mut self.remotes);
        for host in hosts {
            let old = previous.iter().find(|remote| remote.id() == host.id);
            let mut remote = Remote::new(host, credential.as_deref(), old);
            if let Some(old) = old
                && old.host.profile == remote.host.profile
            {
                remote.conn = old.conn.clone();
                remote.sessions = old.sessions.clone();
                remote.summaries = old.summaries.clone();
                remote.password_visit = old.password_visit;
                remote.password_attempt = old.password_attempt;
                remote.visiting = old.visiting;
                remote.generation = old.generation;
            } else if old.is_some_and(|old| old.conn != Conn::Off) {
                self.disconnect(remote.id());
            }
            self.remotes.push(remote);
        }
        for old in previous {
            if !self.remotes.iter().any(|remote| remote.id() == old.id()) && old.conn != Conn::Off {
                self.disconnect(old.id());
            }
        }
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
                let remote = self.remote_mut(&id).expect("listed remote");
                remote.conn = Conn::Off;
                remote.sessions = None;
                remote.summaries.clear();
                remote.generation = 0;
                self.disconnect(&id);
            }
        }
        self.reconcile_approvals();
        self.pump();
    }

    /// Close a remote's connection and forget its chat and drafts.
    pub(crate) fn disconnect(&mut self, id: &str) {
        self.end_connection(id);
        if (self.deciding.as_ref()).is_some_and(|deciding| deciding.remote == id) {
            self.revoke_decision();
        }
        self.parked.remove(id);
        self.chat.take_if(|chat| chat.place.remote == id);
        self.send(Command::Disconnect(id.to_owned()));
    }

    /// Stop a remote's connection attempt and forget a password typed for it, before the worker
    /// gets to it.
    pub(crate) fn end_connection(&mut self, id: &str) {
        if let Some(connection) = self.connections.remove(id) {
            connection.cancel();
        }
    }

    fn connect(&mut self, id: &str, fingerprint: String, password: Option<String>, install: bool) {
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

    /// Flip a remote's connection switch. An unpinned remote first shows its fingerprint.
    pub fn toggle_connection(&mut self, id: &str, enabled: bool) {
        let Some(credential) = self.credential() else {
            self.message = Some((KEY_NEEDED.into(), true));
            return;
        };
        let Some(remote) = self.remote(id).cloned() else {
            return;
        };
        if enabled && !remote.host.verified() {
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
                self.remote_mut(id).expect("remote").enabled = enabled;
                self.reconcile();
            }
        }
    }

    /// Retry a failed remote.
    pub fn retry(&mut self, id: &str) {
        let Some(credential) = self.credential() else {
            return;
        };
        let Some(remote) = self.remote(id) else {
            return;
        };
        if matches!(remote.conn, Conn::Failed(_)) {
            if remote.host.verified() {
                self.connect(id, credential, None, false);
            } else {
                self.toggle_connection(id, true);
            }
        }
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
        self.summary_in_flight = None;
        for remote in &mut self.remotes {
            remote.stale = remote
                .shown()
                .into_iter()
                .map(|session| session.session_id.clone())
                .collect();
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
            remote.shown().into_iter().find_map(|session| {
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
            .filter(|key| !wanted.contains_key(*key))
            .cloned()
            .collect();
        for (remote, session_id) in stale {
            self.approval_watches
                .remove(&(remote.clone(), session_id.clone()));
            self.approvals
                .retain(|approval| approval.remote != remote || approval.session_id != session_id);
            self.send(Command::StopApprovals { remote, session_id });
        }
        for (key, session) in wanted {
            if self.approval_watches.insert(key.clone()) {
                self.send(Command::WatchApprovals {
                    remote: key.0,
                    session,
                });
            }
        }
    }

    // ---- workspaces -----------------------------------------------------------------------

    /// Open one attached session, optionally with one workspace expanded.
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
        let mut visit = match self.take_visit(remote, session_id) {
            Some(visit) => Visit {
                session: session.clone(),
                status: Some("Refreshing workspaces…".into()),
                ..visit
            },
            None => Visit::new(remote, session.clone()),
        };
        if let Some(workspace) = workspace {
            visit.expanded.insert(workspace.to_owned());
        }
        let generation = self.next();
        visit.generation = generation;
        visit.refreshing = true;
        self.show_visit(visit);
        self.send(Command::OpenSession {
            remote: remote.to_owned(),
            generation,
            session,
        });
        self.start_usage();
    }

    /// Take the retained visit of one session.
    pub(crate) fn take_visit(&mut self, remote: &str, session_id: &str) -> Option<Visit> {
        let position = self
            .visits
            .iter()
            .position(|visit| visit.remote == remote && visit.session.session_id == session_id)?;
        self.visits.remove(position)
    }

    /// Present `visit`, dropping the oldest retained one when there are too many.
    pub(crate) fn show_visit(&mut self, mut visit: Visit) {
        visit.occurrence = Occurrence::fresh();
        self.visits.push_front(visit);
        self.visits.truncate(RETAINED_VISITS);
        self.page = Page::Workspaces;
        self.summary_in_flight = None;
    }

    pub(crate) fn start_usage(&mut self) {
        let generation = self.next();
        let Some(visit) = self.visits.front_mut() else {
            return;
        };
        let Some(session) = visit.info().cloned() else {
            return;
        };
        visit.usage.generation = generation;
        visit.usage.current = false;
        visit.usage.error = None;
        let remote = visit.remote.clone();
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
            .and_then(|projection| projection.refresh_time(now_ms, sources, open, |_| {}))
    }

    /// Whether a shell or workspace of the presented session is being created. Its outcome is
    /// awaited in place, so Back waits too.
    pub fn creating(&self) -> bool {
        self.page == Page::Workspaces
            && self
                .visit()
                .is_some_and(|visit| visit.creation == Creation::Creating)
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

    fn creation_allowed(&self) -> bool {
        self.visit().is_some_and(|visit| {
            visit.info().is_some()
                && !matches!(visit.creation, Creation::Creating | Creation::Unknown(_))
        })
    }

    /// Create a shell in one workspace.
    pub fn new_shell(&mut self, workspace: &str) {
        if !self.creation_allowed() {
            return;
        }
        let generation = self.next();
        let visit = self.visits.front_mut().expect("visit");
        visit.creation = Creation::Creating;
        visit.creation_request = Some(generation);
        let session = visit.info().cloned().expect("catalog");
        let remote = visit.remote.clone();
        self.send(Command::Create {
            remote,
            generation,
            session,
            workspace: Some(workspace.to_owned()),
            name: None,
        });
    }

    /// Open the new-workspace page.
    pub fn open_new_workspace(&mut self) {
        if !self.creating() {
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
        let generation = self.next();
        let visit = self.visits.front_mut().expect("visit");
        visit.creation = Creation::Creating;
        visit.creation_request = Some(generation);
        let session = visit.info().cloned().expect("catalog");
        let remote = visit.remote.clone();
        self.send(Command::Create {
            remote,
            generation,
            session,
            workspace: None,
            name: Some(name.to_owned()),
        });
    }

    // ---- pane -----------------------------------------------------------------------------

    /// Open one pane of the current visit.
    pub fn open_pane(&mut self, pane_id: &str) {
        let Some(visit) = self.visit() else {
            return;
        };
        let Some(catalog) = &visit.catalog else {
            return;
        };
        let Some((workspace, entry)) = catalog.workspaces.iter().find_map(|workspace| {
            workspace
                .panes
                .iter()
                .find(|pane| pane.pane_id == pane_id)
                .map(|pane| (workspace, pane))
        }) else {
            return;
        };
        let remote = visit.remote.clone();
        let session = catalog.session.clone();
        let session_name = visit.session.name.clone();
        let workspace_name = workspace.workspace_name.clone();
        let title = entry.title.clone();
        let generation = self.next();
        self.send(Command::StopUsage);
        self.pane = Some(PaneView {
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
            pending: 0,
            submitting: None,
            viewport: None,
        });
        self.page = Page::Pane;
        self.clipboard.open(generation);
        self.send(Command::WatchPane {
            remote,
            generation,
            session,
            pane_id: pane_id.to_owned(),
        });
    }

    /// Re-attach a pane paused by backgrounding.
    pub fn resume_pane(&mut self) {
        let generation = self.next();
        let Some(pane) = &mut self.pane else {
            return;
        };
        if !pane.paused {
            return;
        }
        pane.paused = false;
        pane.generation = generation;
        pane.running = false;
        pane.input = InputState::Off;
        pane.viewport = None;
        pane.status = Some("Opening pane…".into());
        pane.notice = None;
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

    /// Whether the presented pane takes a hardware keyboard's keys now.
    pub fn pane_takes_keys(&self) -> bool {
        self.hardware_keyboard
            && self.page == Page::Pane
            && self.pane.as_ref().is_some_and(|pane| {
                pane.input == InputState::Enabled && !pane.paused && pane.terminal.frame().is_some()
            })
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
            pane.warn(INPUT_FULL);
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

    /// Open a workspace's chat.
    pub fn open_chat(&mut self, workspace: &str) {
        self.open_chat_at(workspace, None);
    }

    /// Open a workspace's chat, on the message a notification points at if there is one.
    pub(crate) fn open_chat_at(&mut self, workspace: &str, target: Option<ChatTarget>) {
        let Some(visit) = self.visit() else {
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
            Some(chat)
                if chat.place.workspace_id == workspace
                    && chat.place.session.session_instance_id
                        == place.session.session_instance_id =>
            {
                chat
            }
            Some(chat) => Chat::new(place, chat.composer),
            None => Chat::new(place, Composer::default()),
        };
        chat.password_visit = self
            .remote(&remote)
            .is_some_and(|entry| entry.password_visit);
        chat.occurrence = Occurrence::fresh();
        self.send(Command::StopUsage);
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
                pane.status = Some(pane.explain("Pane watching paused."));
                // Nothing unconfirmed is ever followed by silent new input.
                pane.resumes = pane.retirement_notice().is_none()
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
                pane.notice = None;
            }
            if let Some(chat) = &mut self.chat {
                chat.pause();
            }
            if let Some(visit) = self.visits.front_mut() {
                visit.usage.generation = 0;
            }
            for remote in &mut self.remotes {
                if remote.conn != Conn::Off {
                    remote.conn = Conn::Off;
                    remote.generation = 0;
                    remote.summaries.clear();
                }
            }
            self.send(Command::StopAll);
            return;
        }
        self.returning = match self.page {
            Page::Workspaces | Page::Chat => true,
            Page::Pane => self.pane.as_ref().is_some_and(|pane| pane.resumes),
            _ => false,
        };
        self.reconcile();
        self.push_changed();
    }

    /// Continue the presented page on `remote`, which just connected after the app came back.
    fn return_to_page(&mut self, remote: &str) {
        let Some(visit) = self
            .visits
            .front()
            .filter(|visit| self.returning && visit.remote == remote)
        else {
            return;
        };
        self.returning = false;
        match self.page {
            Page::Workspaces => {
                let session = visit.session.session_id.clone();
                self.open_session(remote, &session, None);
            }
            Page::Chat => self.with_chat(|chat, generation| chat.resume(generation)),
            Page::Pane => self.resume_pane(),
            _ => {}
        }
    }

    // ---- events ---------------------------------------------------------------------------

    /// Apply a host result.
    pub fn apply(&mut self, event: Event) {
        match event {
            Event::Key(result) => {
                self.key_busy = false;
                let (previous, paired) = (self.credential(), self.push_targets());
                self.key = match result {
                    Ok(key) => {
                        self.message = key.is_none().then(|| (KEY_NEEDED.into(), false));
                        Load::Ready(key)
                    }
                    Err(error) => Load::Failed(format!("Device key unavailable: {error}")),
                };
                if previous != self.credential() {
                    self.push_identity_changed(paired.unwrap_or_default());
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
            Event::AppearanceSaved(result) => {
                self.appearance_status = result
                    .err()
                    .map(|error| format!("Could not save appearance: {error}"))
                    .unwrap_or_default();
            }
            Event::KeyForgotten(result) => {
                self.key_busy = false;
                match result {
                    Ok(()) => {
                        let paired = self.push_targets();
                        self.push_identity_changed(paired.unwrap_or_default());
                        self.key = Load::Ready(None);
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
                let Some(entry) = self
                    .remote_mut(&remote)
                    .filter(|entry| entry.generation == generation)
                else {
                    return;
                };
                match result {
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
                let Some(entry) = self
                    .remote_mut(&remote)
                    .filter(|entry| entry.generation == generation)
                else {
                    return;
                };
                match status {
                    Discovery::Connecting(message) => entry.conn = Conn::Connecting(message),
                    Discovery::Retrying(message) => entry.conn = Conn::Retrying(message),
                    Discovery::Connected(sessions) => {
                        entry.conn = Conn::Connected;
                        entry.sessions = Some(sessions);
                        self.reconcile_chat_sessions(&remote);
                        self.return_to_page(&remote);
                        self.reconcile_approvals();
                        self.pump();
                    }
                    Discovery::Failed(fault) => {
                        entry.conn = Conn::Failed(fault);
                        if !entry.password_attempt {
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
                let awaited = self.refreshing.get(&remote) == Some(&generation);
                if awaited {
                    self.refreshing.remove(&remote);
                }
                let mut failed = None;
                if let Some(entry) = self
                    .remote_mut(&remote)
                    .filter(|entry| entry.generation == generation)
                {
                    match result {
                        Ok(sessions) => entry.sessions = Some(sessions),
                        Err(fault) if awaited => failed = Some(fault),
                        Err(_) => {}
                    }
                }
                if let Some(fault) = failed {
                    let message = format!("Could not refresh sessions: {}", fault.message);
                    let terminal = fault.kind == FaultKind::Authority;
                    self.host_failed(&remote, message.clone(), terminal);
                    self.message = Some((message, true));
                }
                self.reconcile_chat_sessions(&remote);
                if self.refreshing.is_empty()
                    && self.manage_status.as_deref() == Some("Refreshing sessions…")
                {
                    self.manage_status = None;
                }
                self.reconcile_approvals();
            }
            Event::Summary {
                remote,
                generation,
                session_id,
                result,
            } => {
                if self
                    .summary_in_flight
                    .as_ref()
                    .map(|(_, _, current)| *current)
                    != Some(generation)
                {
                    return;
                }
                self.summary_in_flight = None;
                if let Some(entry) = self.remote_mut(&remote) {
                    let summary = match result {
                        Ok(catalog) => Summary::Ready(
                            catalog
                                .workspaces
                                .iter()
                                .map(|workspace| {
                                    (
                                        workspace.workspace_id.clone(),
                                        workspace.workspace_name.clone(),
                                        workspace.panes.len(),
                                    )
                                })
                                .collect(),
                        ),
                        Err(fault) if fault.kind == FaultKind::Refused => {
                            Summary::Unavailable(fault.message)
                        }
                        Err(_) => Summary::Unavailable(String::new()),
                    };
                    entry.stale.remove(&session_id);
                    entry.summaries.insert(session_id, summary);
                }
                self.pump();
            }
            Event::Catalog { generation, result } => {
                let Some(visit) = self
                    .visits
                    .front_mut()
                    .filter(|visit| visit.generation == generation)
                else {
                    return;
                };
                visit.refreshing = false;
                match result {
                    Ok(catalog) => {
                        let missing: Vec<String> = visit
                            .expanded
                            .iter()
                            .filter(|id| {
                                !catalog
                                    .workspaces
                                    .iter()
                                    .any(|workspace| &&workspace.workspace_id == id)
                            })
                            .cloned()
                            .collect();
                        visit.status = (!missing.is_empty())
                            .then(|| "That workspace is no longer available.".into());
                        if let Creation::Unknown(_) = visit.creation {
                            visit.creation = Creation::Idle;
                        }
                        let watch = visit.show_catalog(catalog);
                        let remote = visit.remote.clone();
                        self.reconcile_chat_workspaces(&remote);
                        if watch && self.page == Page::Workspaces {
                            self.start_usage();
                        }
                    }
                    Err(fault) => {
                        let remote = visit.remote.clone();
                        if fault.kind == FaultKind::Refused {
                            let session = visit.session.session_id.clone();
                            self.session_refused(&remote, &session, fault.message);
                        } else {
                            let message = format!("Could not read workspaces: {}", fault.message);
                            self.host_failed(&remote, message, fault.kind == FaultKind::Authority);
                        }
                    }
                }
            }
            Event::Created {
                generation,
                outcome,
            } => {
                let Some(position) = (self.visits.iter())
                    .position(|visit| visit.creation_request == Some(generation))
                else {
                    return;
                };
                let presented = position == 0 && self.page == Page::Workspaces;
                let visit = &mut self.visits[position];
                visit.creation_request = None;
                visit.creation = match outcome {
                    CreationOutcome::Accepted(catalog) => {
                        // A daemon that restarted meanwhile no longer has what was created.
                        if visit.info().is_some_and(|session| {
                            session.session_instance_id == catalog.session.session_instance_id
                        }) {
                            visit.supersede_read();
                            visit.catalog = Some(catalog);
                        }
                        if presented && matches!(self.modal, Some(Modal::NewWorkspace { .. })) {
                            self.modal = None;
                        }
                        Creation::Idle
                    }
                    CreationOutcome::Rejected(message) => Creation::Failed(message),
                    CreationOutcome::Unknown(error) => {
                        visit.supersede_read();
                        Creation::Unknown(format!("{CREATION_UNKNOWN}\n{error}"))
                    }
                };
            }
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
                        visit.usage.current = false;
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
                if !running && pane.input != InputState::Blocked {
                    pane.input = InputState::Off;
                }
                self.maybe_enable();
            }
            Event::PaneEnded(generation, result) => {
                let Some(pane) = self.pane_for(generation) else {
                    return;
                };
                let remote = pane.remote.clone();
                let message = match result {
                    Ok(()) => pane.explain("Pane closed."),
                    Err(fault) if fault.kind == FaultKind::Refused => pane.explain(fault.message),
                    Err(fault) => {
                        let message = pane.explain(format!("Pane watch ended: {}", fault.message));
                        self.host_failed(&remote, message, fault.kind == FaultKind::Authority);
                        return;
                    }
                };
                self.pane = None;
                self.clipboard.interrupt();
                if self.page == Page::Pane {
                    self.page = Page::Workspaces;
                    self.start_usage();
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
                approvals,
            } => {
                if !self
                    .approval_watches
                    .contains(&(remote.clone(), session_id.clone()))
                {
                    return;
                }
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
                error,
            } => {
                if !self
                    .approval_watches
                    .contains(&(remote.clone(), session_id.clone()))
                {
                    return;
                }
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
            Event::HardwareKeyboard(present) => self.hardware_keyboard = present,
            Event::PairingDue { host, generation } => self.pairing_due(&host, generation),
            Event::Uploaded { at, id, result } => {
                if let Some(chat) = self.chat_of(&at.remote) {
                    chat.uploaded(&at, id, result);
                }
                self.settle_chat(&at.remote);
            }
            Event::Posted { remote, outcome } => {
                if let Some(chat) = self.chat_of(&remote) {
                    chat.posted(outcome);
                }
                self.settle_chat(&remote);
            }
            event => {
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

    /// Show a chat's notice and retire its remote when the chat found its authority changed.
    fn settle_chat(&mut self, remote: &str) {
        let Some(chat) = self.chat_of(remote) else {
            return;
        };
        let toast = chat.toast.take();
        let lost = std::mem::take(&mut chat.authority_lost);
        if toast.is_some() {
            self.toast = toast;
        }
        if lost {
            let message = "Authority changed; review this remote before reconnecting";
            self.host_failed(remote, message.into(), true);
        }
    }

    /// Drop everything a remote was showing after its connection failed, and explain on Manage if
    /// it was on screen. It connects again with backoff unless its authority changed.
    fn host_failed(&mut self, id: &str, message: String, terminal: bool) {
        let shown = match self.page {
            Page::Workspaces => self.visit().map(|visit| &visit.remote),
            Page::Pane => self.pane.as_ref().map(|pane| &pane.remote),
            Page::Chat => self.chat.as_ref().map(|chat| &chat.place.remote),
            _ => None,
        }
        .is_some_and(|remote| remote == id);
        self.disconnect(id);
        self.visits.retain(|visit| visit.remote != id);
        if self.pane.take_if(|pane| pane.remote == id).is_some() {
            self.clipboard.interrupt();
        }
        if let Some(entry) = self.remote_mut(id) {
            entry.sessions = None;
            entry.summaries.clear();
            entry.generation = 0;
            entry.conn = if terminal {
                Conn::Failed(Fault {
                    message: message.clone(),
                    kind: FaultKind::Authority,
                })
            } else {
                Conn::Off
            };
        }
        if shown {
            self.send(Command::StopUsage);
            self.modal = None;
            self.page = Page::Manage;
            self.message = Some((message, true));
        }
        self.reconcile();
    }

    /// A session refused to open: forget its visit and show why on its Home card, or above the
    /// cards if it has none, as after an alert of a remote that is switched off.
    fn session_refused(&mut self, id: &str, session: &str, message: String) {
        self.visits
            .retain(|visit| visit.remote != id || visit.session.session_id != session);
        self.go_home();
        let Some(entry) = self
            .remote_mut(id)
            .filter(|entry| (entry.shown().iter()).any(|attached| attached.session_id == session))
        else {
            self.push.notice = message;
            return;
        };
        entry.stale.remove(session);
        entry
            .summaries
            .insert(session.to_owned(), Summary::Unavailable(message));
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
    use bkpr_foreground_transport::HostProfile;

    fn key() -> DeviceKey {
        DeviceKey {
            fingerprint: "SHA256:JjpNvkFIj7hyFLADIznbufDI2hTBbfzxMIS/PCVS7KU".into(),
            public_line: None,
        }
    }

    fn fixed() -> HostEntry {
        let pin =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";
        HostEntry::fixed(HostProfile::new("tower.example.org", "me", "", pin).unwrap())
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

    #[test]
    fn a_lost_approval_watch_is_reported_once_it_can_no_longer_ask() {
        let ended = |session: &str, error: Option<&str>| Event::ApprovalsEnded {
            remote: "cli".into(),
            session_id: session.into(),
            error: error.map(str::to_owned),
        };
        let mut model = ready();
        connected(&mut model);
        model.toggle_session("cli", "s2", true);
        for ignored in [ended("s2", None), ended("s1", Some("late"))] {
            model.apply(ignored);
            assert!(model.prompt().is_none());
        }
        model.apply(ended("s2", Some("early eof")));
        assert_eq!(
            model.prompt().expect("notice").message,
            "tower.example.org · s2: backend confirmations unavailable: early eof"
        );
        model.answer_prompt(true);
        assert!(model.prompt().is_none());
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
        let creating = model.visit().unwrap().creation_request.unwrap();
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
            assert!(model.visits.is_empty() && model.pane.is_none());
            assert_eq!(
                model.message.as_ref().unwrap().0,
                "Pane watch ended: early eof"
            );
            let connects = model.take_commands().iter().any(
                |command| matches!(command, Command::Connect { host, .. } if host.id == remote),
            );
            assert_eq!(connects, reconnects);
        }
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
            let left = model.remote("cli").unwrap().generation;
            model.go_home();
            model.apply(failed(left, &kind));
            assert!(model.remote("cli").unwrap().connected());
            model.open_manage();
            model.apply(failed(left, &kind));
            assert!(model.remote("cli").unwrap().connected());

            model.take_commands();
            let generation = model.remote("cli").unwrap().generation;
            model.apply(failed(generation, &kind));
            assert!(!model.remote("cli").unwrap().connected());
            assert!(model.remote("other").unwrap().connected());
            assert_eq!(model.page, Page::Manage);
            assert_eq!(
                model.message.as_ref().unwrap().0,
                "Could not refresh sessions: early eof"
            );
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
                CreationOutcome::Accepted(crate::fixtures::catalog()),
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
            let generation = model.visit().unwrap().creation_request.unwrap();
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
        let mut model = ready();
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
        assert!(!model.modal.as_ref().expect("form").same_form(&opened));
    }

    #[test]
    fn unpinned_remote_shows_its_fingerprint_before_any_trust() {
        let mut model = ready();
        let dir = std::env::temp_dir().join(format!("bkpr-rune-model-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hosts.json");
        let profile = HostProfile::new("tower.example.org", "me", "", "").unwrap();
        let id = crate::hosts::apply(&path, Change::Add(profile))
            .unwrap()
            .unwrap();
        let hosts = crate::hosts::load(Some(&path), &[]).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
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

    #[test]
    fn a_refused_key_stays_reported_after_later_keys_are_accepted() {
        let (mut model, generation) = typing();
        for _ in 0..2 {
            assert!(model.pane_input(PaneInput::Text(")".into())));
        }
        model.apply(Event::InputRefused(
            generation,
            PaneInputSubmitError::Full,
            None,
        ));
        model.apply(Event::Input(generation, PaneInputOutcome::Accepted, None));
        let pane = model.pane.as_ref().unwrap();
        assert_eq!((pane.pending, pane.input), (0, InputState::Enabled));
        assert_eq!(pane.message(), Some(INPUT_FULL));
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

    #[test]
    fn a_backgrounded_pane_re_attaches_only_without_unconfirmed_input() {
        for unconfirmed in [false, true] {
            let (mut model, _) = typing();
            let remote = model.pane.as_ref().expect("pane").remote.clone();
            if unconfirmed {
                assert!(model.pane_input(PaneInput::Text("a".into())));
            }
            model.set_foreground(false);
            assert!(model.pane.as_ref().expect("pane").paused);
            model.take_commands();
            model.set_foreground(true);
            model.return_to_page(&remote);
            let watched = model
                .take_commands()
                .iter()
                .any(|command| matches!(command, Command::WatchPane { .. }));
            assert_eq!(watched, !unconfirmed);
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

    #[test]
    fn a_creation_settles_after_the_app_came_back() {
        let unknown = || CreationOutcome::Unknown("timeout".into());
        for (outcome, settled) in [
            (
                CreationOutcome::Accepted(crate::fixtures::catalog()),
                Creation::Idle,
            ),
            (
                unknown(),
                Creation::Unknown(format!("{CREATION_UNKNOWN}\ntimeout")),
            ),
        ] {
            let mut model = workspaces();
            model.new_shell("workspace-docs");
            let created = model.visit().unwrap().creation_request.unwrap();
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
            // The read started before the receipt, so it may not list what was created.
            model.apply(Event::Catalog {
                generation: read,
                result: Ok(PaneCatalog {
                    workspaces: Vec::new(),
                    ..crate::fixtures::catalog()
                }),
            });
            let visit = model.visit().unwrap();
            assert_eq!(visit.creation, settled);
            assert!(!visit.refreshing);
            assert_eq!(visit.catalog.as_ref().unwrap().workspaces.len(), 2);
        }
    }

    #[test]
    fn a_creation_receipt_never_restores_an_ended_session_runtime() {
        let mut model = workspaces();
        model.new_shell("workspace-docs");
        let created = model.visit().unwrap().creation_request.unwrap();
        let mut restarted = crate::fixtures::catalog();
        restarted.session.session_instance_id = "instance-2".into();
        model.visit_mut().unwrap().catalog = Some(restarted);
        model.apply(Event::Created {
            generation: created,
            outcome: CreationOutcome::Accepted(crate::fixtures::catalog()),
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
            model.set_foreground(true);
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
}
