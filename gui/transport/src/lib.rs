//! Foreground proof of embedded SSH and Bkpr native session attachment.

use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{
    ClientAuthority, Operation, PROTOCOL_VERSION, PaneRequest, Payload, Request, Response,
    remote_wire::{self, Control, Hello, Welcome},
    scene_wire,
    wire::{self, Kind},
};
use futures::future::poll_fn;
use p256::{
    ecdsa::{Signature, VerifyingKey, signature::Verifier as _},
    elliptic_curve::zeroize::Zeroizing,
    pkcs8::DecodePublicKey as _,
};
use russh::{
    Channel, ChannelId as SshChannelId, ChannelMsg, ChannelOpenFailure, Disconnect, MethodKind,
    Sig, client, keys, keys::ssh_encoding::Encode as _,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::{
    fmt,
    future::Future,
    net::{IpAddr, Shutdown, SocketAddr},
    num::NonZeroU32,
    path::{Path, PathBuf},
    str::FromStr,
    sync::{Arc, LazyLock, Mutex, OnceLock},
    task::Poll,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::{Instant, MissedTickBehavior, interval_at, timeout},
};
use tokio_util::compat::{FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};

mod catalog;
mod chat;
mod clipboard;
mod consent;
mod enrollment;
mod observer;
mod pane_input;
mod profile;
mod prompts;
mod push;
mod usage;
pub use profile::{HostProfile, HostProfiles, RemotePreferences, SavedProfile};

pub use bkpr_protocol::channels::{
    AttachmentDescriptor, AttachmentId, AttachmentKind, ChannelId, MAX_ATTACHMENTS, MessageId,
    PostIntent,
};
pub use bkpr_protocol::roles::{RoleApproval, RoleGrant, RoleRequestId};
pub use bkpr_protocol::usage::{UsageThresholds, UsageView};
pub use bkpr_protocol::{
    ClipboardContent, ClipboardLocation, ClipboardOperation, ClipboardPending, ClipboardRequest,
    ClipboardResponse, ClipboardResult,
};
pub use bkpr_protocol::{
    HarnessKind, NotificationKind, NotificationPolicy, NotificationScope, PushDestinationInfo,
    PushEndpointPolicy, PushJobDiagnostic, PushRevision, PushSubscription, SessionInfo, Size,
};
pub use catalog::{
    CreationOutcome, PaneCatalog, PaneEntry, PaneRepository, SessionEntry, SessionListFailed,
    WorkspaceEntry, create_agent, create_shell, list_existing_panes, list_existing_sessions,
    list_managed_harnesses,
};
pub use chat::{
    ANSWER_NO, ANSWER_YES, AnswerError, AnsweredQuestion, OpenForms, OpenQuestions, Question,
    QuestionAnswer, QuestionAnswers, QuestionDecision, QuestionForm, QuestionKind, QuestionOption,
    QuestionOutcome, QuestionState, QuestionStatus, WorkspaceChannels, read_question_form,
    resolve_question,
};
pub use chat::{
    AttachmentBytes, AttachmentPreview, AuthorIdentity, ChannelAttachmentSpan, ChannelEntry,
    ChannelMentionSpan, ChannelPage, ChannelResolvedMentionSpan, ChannelRosterEntry, ChannelUpdate,
    ChannelWatchUpdates, DownloadedAttachment, HistoryBound, HistoryPage, MAX_ATTACHMENT_BYTES,
    MAX_MENTIONS, MAX_POST_BYTES, MessageAttachment, MessageEntry, MessagePresentation,
    MessageRecipient, PostMentions, PostOutcome, download_attachment_with_progress,
    find_workspace_channel, list_workspace_channels, new_post_key, post_channel, read_attachment,
    read_attachment_preview, read_channel_history, read_channel_roster, upload_channel_file,
    watch_channel,
};
pub use clipboard::{ClipboardDecision, ClipboardReceiver, ClipboardSender, clipboard_channel};
pub use consent::ConsentAccess;
pub use enrollment::enroll_ssh_key;
pub use observer::{PaneScene, watch_existing_with_input};
pub use pane_input::{
    PaneInput, PaneInputOutcome, PaneInputReceiver, PaneInputSender, PaneInputSubmitError,
    pane_input_channel,
};
pub use prompts::{RoleDecision, watch_role_approvals};
pub use push::{
    HostPush, NotificationDestination, PushHostError, new_push_request_id, notification_catalog,
};
pub use usage::watch_usage;

/// One explicit SSH endpoint, its account and trust material.
pub struct Endpoint {
    /// SSH address, account and absolute remote Bkpr executable.
    pub config: Config,
    /// Exact Ed25519 host key, verified before any user credential is used.
    pub pin: HostPin,
    /// SSH user identity, used only after host verification.
    pub identity: UserIdentity,
}

const MAX_METADATA: usize = 8 * 1024 * 1024;
const MAX_ACK: usize = 64 * 1024;
const DEFAULT_SSH_PORT: u16 = 22;
const DEFAULT_REMOTE_BKPR_BIN: &str = "bkpr";
const HOST_KEY_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// A validated SSH destination. Parsing never performs network I/O.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SshAddress(Address);

#[derive(Clone, Debug, Eq, PartialEq)]
enum Address {
    Socket(SocketAddr),
    Dns { name: String, port: u16 },
}

impl FromStr for SshAddress {
    type Err = anyhow::Error;

    fn from_str(input: &str) -> Result<Self> {
        // A 253-byte DNS name can also carry a root dot, colon and 5-byte port.
        ensure!(input.len() <= 260, "SSH address is too long");
        if let Ok(socket) = input.parse::<SocketAddr>() {
            ensure!(socket.port() != 0, "SSH port must be nonzero");
            return Ok(Self(Address::Socket(socket)));
        }

        // An unbracketed IPv6 literal is always a host, never split for a port.
        let literal = input
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .filter(|host| host.contains(':'))
            .unwrap_or(input);
        if let Ok(ip) = literal.parse::<IpAddr>() {
            return Ok(Self(Address::Socket(SocketAddr::new(ip, DEFAULT_SSH_PORT))));
        }

        let (name, port) = match input.split_once(':') {
            Some((name, port)) => {
                ensure!(
                    !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()),
                    "SSH port must be a decimal number (use [IPv6]:port for IPv6)"
                );
                let port: u16 = port.parse().context("SSH port must be at most 65535")?;
                ensure!(port != 0, "SSH port must be nonzero");
                (name, port)
            }
            None => (input, DEFAULT_SSH_PORT),
        };
        let domain = name.strip_suffix('.').unwrap_or(name);
        ensure!(
            domain.len() <= 253
                && domain.split('.').all(|label| {
                    !label.is_empty()
                        && label.len() <= 63
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                }),
            "SSH address must be a DNS name or IP address, optionally with a port"
        );
        // Don't pass legacy/ambiguous numeric IPv4 spellings (octal,
        // hexadecimal, shortened or out-of-range) to the system resolver.
        ensure!(
            !domain.split('.').all(|label| {
                label.bytes().all(|byte| byte.is_ascii_digit())
                    || label
                        .strip_prefix("0x")
                        .or_else(|| label.strip_prefix("0X"))
                        .is_some_and(|hex| {
                            !hex.is_empty() && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
                        })
            }),
            "Invalid or ambiguous IPv4 address"
        );
        Ok(Self(Address::Dns {
            name: name.to_ascii_lowercase(),
            port,
        }))
    }
}

impl SshAddress {
    /// Hostname or numeric IP without the port, for display.
    pub fn host(&self) -> std::borrow::Cow<'_, str> {
        match &self.0 {
            Address::Socket(socket) => socket.ip().to_string().into(),
            Address::Dns { name, .. } => name.as_str().into(),
        }
    }

    /// The nonzero port, including the default port when not supplied.
    pub fn port(&self) -> u16 {
        match &self.0 {
            Address::Socket(socket) => socket.port(),
            Address::Dns { port, .. } => *port,
        }
    }
}

impl fmt::Display for SshAddress {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Address::Socket(SocketAddr::V6(socket))
                if socket.port() == DEFAULT_SSH_PORT && socket.scope_id() == 0 =>
            {
                fmt::Display::fmt(socket.ip(), formatter)
            }
            Address::Socket(SocketAddr::V4(socket)) if socket.port() == DEFAULT_SSH_PORT => {
                fmt::Display::fmt(socket.ip(), formatter)
            }
            Address::Socket(socket) => fmt::Display::fmt(socket, formatter),
            Address::Dns { name, port } if *port == DEFAULT_SSH_PORT => formatter.write_str(name),
            Address::Dns { name, port } => write!(formatter, "{name}:{port}"),
        }
    }
}

impl Serialize for SshAddress {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Preserve the numeric address format used by existing profile files.
        match &self.0 {
            Address::Socket(socket) => serializer.collect_str(socket),
            Address::Dns { .. } => serializer.collect_str(self),
        }
    }
}

impl<'de> Deserialize<'de> for SshAddress {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct AddressVisitor;

        impl serde::de::Visitor<'_> for AddressVisitor {
            type Value = SshAddress;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a DNS name or IP address, optionally with a port")
            }

            fn visit_str<E: serde::de::Error>(self, input: &str) -> Result<Self::Value, E> {
                input.parse().map_err(E::custom)
            }
        }

        deserializer.deserialize_str(AddressVisitor)
    }
}

impl SshAddress {
    async fn connect(&self) -> std::io::Result<TcpStream> {
        match &self.0 {
            Address::Socket(socket) => TcpStream::connect(*socket).await,
            Address::Dns { name, port } => TcpStream::connect((name.as_str(), *port)).await,
        }
    }
}

/// Explicit connection settings; no OpenSSH config or environment identity.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// DNS name or numeric IP, with port 22 as the default.
    pub address: SshAddress,
    /// SSH account used for explicit authentication.
    pub username: String,
    /// `bkpr` in the remote shell's PATH, or an absolute UTF-8 executable path.
    #[serde(default = "default_remote_bkpr_bin")]
    pub remote_bkpr_bin: String,
}

fn default_remote_bkpr_bin() -> String {
    DEFAULT_REMOTE_BKPR_BIN.into()
}

/// Explicitly trusted Ed25519 host key, frozen for use across SSH connections.
#[derive(Clone, Copy)]
pub struct HostPin(keys::ssh_key::public::Ed25519PublicKey);

impl HostPin {
    /// Read an OpenSSH public key file once, rejecting malformed or non-Ed25519 keys.
    pub fn read(path: &Path) -> Result<Self> {
        let key = keys::load_public_key(path).context("reading explicit SSH host key pin")?;
        Self::from_key(&key)
    }

    fn from_key(key: &keys::PublicKey) -> Result<Self> {
        key.key_data()
            .ed25519()
            .copied()
            .map(Self)
            .context("SSH host pin must be Ed25519")
    }
}

/// An untrusted observation from a completed SSH key exchange.
#[derive(Debug)]
pub struct ObservedHostKey {
    /// Canonical OpenSSH Ed25519 host public key line.
    pub pin_line: String,
    /// OpenSSH SHA-256 fingerprint for independent comparison.
    pub fingerprint: String,
}

/// Observe the key of a server that proved possession during key exchange.
///
/// No user identity is consulted or authenticated, and no channel is opened.
/// The bounded probe always closes its socket and cannot authorize later use.
pub async fn discover_host_key(address: &SshAddress) -> Result<ObservedHostKey> {
    timeout(HOST_KEY_PROBE_TIMEOUT, async {
        let (sender, mut received) = oneshot::channel();
        let (_ssh, _owned) = connect_ssh(address, ObserveHost(Some(sender)), false)
            .await
            .context("negotiating SSH host key discovery")?;
        // The handler receives the key only after Russh verifies the exchange
        // signature. Do not publish it until Russh has completed the handshake.
        let key = received
            .try_recv()
            .context("missing verified SSH host key")?;
        Ok(ObservedHostKey {
            pin_line: key.to_openssh().context("encoding SSH host public key")?,
            fingerprint: key.fingerprint(keys::HashAlg::Sha256).to_string(),
        })
    })
    .await
    .context("SSH host key discovery timed out")?
}

/// Explicit SSH user credentials, used only after verification of the pinned host.
pub struct UserIdentity {
    key: UserKey,
    expected: OnceLock<keys::PublicKey>,
}

enum UserKey {
    Ed25519File(PathBuf),
    PinnedFile(PathBuf, String),
    SecureSigner(Arc<dyn SecureSigner>),
    VisitPassword(VisitPassword),
}

struct VisitPassword {
    credential: Mutex<Option<Zeroizing<String>>>,
    attempt: tokio::sync::Mutex<()>,
}

impl VisitPassword {
    fn retire(&self) {
        drop(
            self.credential
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take(),
        );
    }

    async fn authenticate(
        &self,
        ssh: &mut client::Handle<PinnedHost>,
        username: &str,
    ) -> Result<()> {
        // Jobs own separate pinned sockets. Serialize their authentication so
        // refusal or an ambiguous password exchange retires the visit secret
        // before any other job can reuse it.
        let _attempt = self.attempt.lock().await;
        let password = self
            .credential
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|secret| Zeroizing::new((**secret).clone()))
            .context(AuthorityChanged("SSH password visit has ended"))?;
        // Dropping an in-flight password request is ambiguous too.
        let mut retire = RetirePasswordOnFailure(Some(self));
        authenticate_password(ssh, username, password).await?;
        retire.0 = None;
        Ok(())
    }
}

struct RetirePasswordOnFailure<'a>(Option<&'a VisitPassword>);

impl Drop for RetirePasswordOnFailure<'_> {
    fn drop(&mut self) {
        if let Some(visit) = self.0 {
            visit.retire();
        }
    }
}

impl UserIdentity {
    /// Use an unencrypted Ed25519 OpenSSH private key. The first public key
    /// loaded after host verification is bound for the lifetime of this identity.
    pub fn ed25519_file(path: PathBuf) -> Self {
        Self {
            key: UserKey::Ed25519File(path),
            expected: OnceLock::new(),
        }
    }

    /// Bind an explicit key file to the public fingerprint that authorized remembered visits.
    pub fn ed25519_file_pinned(path: PathBuf, fingerprint: String) -> Self {
        Self {
            key: UserKey::PinnedFile(path, fingerprint),
            expected: OnceLock::new(),
        }
    }

    /// Use a non-exportable P-256 signer. Bind its first verified public key.
    pub fn secure_signer(signer: Arc<dyn SecureSigner>) -> Self {
        Self {
            key: UserKey::SecureSigner(signer),
            expected: OnceLock::new(),
        }
    }

    /// Retain an SSH password in memory only for the current foreground visit.
    /// This identity cannot install a key or scope saved preferences.
    pub fn password_for_visit(password: String) -> Result<Self> {
        let password = Zeroizing::new(password);
        ensure!(!password.is_empty(), "SSH password is empty");
        Ok(Self {
            key: UserKey::VisitPassword(VisitPassword {
                credential: Mutex::new(Some(password)),
                attempt: tokio::sync::Mutex::new(()),
            }),
            expected: OnceLock::new(),
        })
    }

    /// Whether this identity must be discarded when its foreground visit ends.
    pub fn uses_visit_password(&self) -> bool {
        matches!(&self.key, UserKey::VisitPassword(_))
    }

    /// Zeroize the visit password and prevent further SSH password requests.
    /// The caller also cancels any in-flight jobs on visit retirement.
    pub fn retire_password_visit(&self) {
        if let UserKey::VisitPassword(visit) = &self.key {
            visit.retire();
        }
    }

    fn check(&self, key: &keys::PublicKey) -> Result<()> {
        if self.expected.get().is_none()
            && let UserKey::PinnedFile(_, fingerprint) = &self.key
        {
            ensure!(
                key.fingerprint(Default::default()).to_string() == *fingerprint,
                AuthorityChanged("SSH user key no longer matches the saved preference")
            );
        }
        let expected = self.expected.get_or_init(|| key.clone());
        ensure!(
            expected.key_data() == key.key_data(),
            AuthorityChanged("SSH user key changed")
        );
        Ok(())
    }
}

/// The previously selected transport identity or native scope is no longer authorized.
#[derive(Debug)]
pub struct AuthorityChanged(
    /// Short diagnostic describing which authority check failed.
    pub &'static str,
);

impl std::fmt::Display for AuthorityChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for AuthorityChanged {}

/// The remote helper refused to open the requested session before attachment.
///
/// Returned from a typed helper `Failure` receipt, including an incompatible native
/// wire family or a session resolution/startup error. Callers must keep the saved
/// remote and selected session instead of treating this as changed authority.
#[derive(Debug)]
pub struct SessionRefused {
    /// Bounded helper diagnostic suitable for showing to the user.
    pub message: String,
    /// Helper native wire family when the refusal was a family mismatch.
    pub helper_family: Option<NonZeroU32>,
}

impl fmt::Display for SessionRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "remote helper rejected session: {}", self.message)
    }
}

impl std::error::Error for SessionRefused {}

/// An SSH authentication refusal explicitly advertised SSH password auth.
#[derive(Debug)]
pub struct SshPasswordAvailable;

impl fmt::Display for SshPasswordAvailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("The SSH server offers password authentication")
    }
}

impl std::error::Error for SshPasswordAvailable {}

/// Synchronous access to one non-exportable P-256 identity.
///
/// The transport invokes these methods on a bounded worker independent of the SSH
/// runtime. Dropping the exchange closes its socket and discards any result, but
/// cannot interrupt a provider call already in progress.
pub trait SecureSigner: Send + Sync {
    /// Return the identity's public key as DER-encoded SubjectPublicKeyInfo.
    fn public_key_spki_der(&self) -> Result<Vec<u8>>;

    /// Sign the full SSH message using ECDSA with SHA-256, returning a DER signature.
    ///
    /// `message` is not a digest. Return an error if this identity can no longer sign.
    fn sign_p256_der(&self, message: &[u8]) -> Result<Vec<u8>>;
}

/// Validate a DER-encoded P-256 SubjectPublicKeyInfo and convert it to an SSH public key.
///
/// The result can be used to derive the OpenSSH key line and fingerprint without loading
/// any private key material.
pub fn p256_public_key(spki: &[u8]) -> Result<keys::PublicKey> {
    Ok(p256_ssh_key(&p256_verifying_key(spki)?))
}

/// Return the canonical OpenSSH `authorized_keys` line for a DER-encoded P-256 public key.
pub fn openssh_public_key(spki: &[u8]) -> Result<String> {
    Ok(p256_public_key(spki)?.to_openssh()?)
}

fn p256_verifying_key(spki: &[u8]) -> Result<VerifyingKey> {
    VerifyingKey::from_public_key_der(spki).context("decoding P-256 SSH user public key")
}

fn p256_ssh_key(key: &VerifyingKey) -> keys::PublicKey {
    keys::ssh_key::public::EcdsaPublicKey::from(key).into()
}

/// Native metadata receipt, returned only after attachment and helper closure are confirmed.
#[derive(Serialize)]
pub struct Inspection {
    /// Exact live session identity returned by both helper and native daemon.
    pub session: SessionInfo,
    /// Metadata from the authenticated native Inspect request.
    pub inspect: Value,
    /// Bounded visible scene sample, present only for an explicitly selected pane.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<PaneSample>,
    /// The native daemon acknowledged detach of this attachment.
    pub detached: bool,
}

/// Geometry, revision and top-left text sampled from one decoded canonical scene.
#[derive(Serialize)]
pub struct PaneSample {
    /// Exact pane ID passed to the native read-only Inspect operation.
    pub pane_id: String,
    /// Canonical frame revision.
    pub scene_revision: u64,
    /// Canonical grid and cell-pixel geometry.
    pub size: Size,
    /// Text of up to four rows and 32 cells per row, excluding concealed text.
    pub sample: Vec<String>,
}

/// Attach once to an existing session, inspect it, and detach without creating or closing it.
///
/// The SSH user identity is loaded only after verification of the frozen host
/// pin. This requires a Tokio I/O/time runtime.
/// Selecting a pane additionally reads its current scene without granting a view,
/// sizing rights, input or clipboard access. The deadline covers the exchange
/// from connect through detach. Timeout, error or dropping the future closes
/// the owned connection without retrying any request.
pub async fn inspect_existing(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session_name: String,
    pane: Option<String>,
    deadline: Duration,
) -> Result<Inspection> {
    let prepared = prepare(config, pin, session_name, None)?;
    let (session, (inspect, pane)) = timeout(
        deadline,
        exchange(config, identity, prepared, None, async move |client, _| {
            inspect(client, pane).await
        }),
    )
    .await
    .context("foreground SSH transport deadline expired")??;
    Ok(Inspection {
        session,
        inspect,
        pane,
        detached: true,
    })
}

struct SessionFence<'a> {
    session_id: &'a str,
    daemon_id: &'a str,
    session_instance_id: Option<&'a str>,
}

impl SessionFence<'_> {
    fn validate(&self) -> Result<()> {
        validate_identity(self.session_id, "session ID")?;
        validate_identity(self.daemon_id, "daemon ID")?;
        if let Some(instance) = self.session_instance_id {
            validate_identity(instance, "session instance ID")?;
        }
        Ok(())
    }

    fn check(&self, session: &SessionInfo) -> Result<()> {
        ensure!(
            session.session_id == self.session_id && session.daemon_id == self.daemon_id,
            AuthorityChanged("selected session identity changed")
        );
        ensure!(
            self.session_instance_id
                .is_none_or(|instance| session.session_instance_id == instance),
            AuthorityChanged("selected session instance changed")
        );
        Ok(())
    }
}

fn validate_identity(id: &str, field: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= remote_wire::MAX_IDENTITY
            && !id.chars().any(char::is_control),
        "invalid or excessive {field}"
    );
    Ok(())
}

struct PreparedNative<'a> {
    exec: PreparedExec,
    hello: Hello,
    fence: Option<SessionFence<'a>>,
}

fn prepare_exact_session<'a>(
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

fn prepare<'a>(
    config: &Config,
    pin: &HostPin,
    session_name: String,
    fence: Option<SessionFence<'a>>,
) -> Result<PreparedNative<'a>> {
    if let Some(fence) = &fence {
        fence.validate()?;
    }
    let exec = prepare_exec(config, pin, ExecCommand::Helper)?;
    let mut hello = Hello {
        session_name,
        native_family: PROTOCOL_VERSION,
        required_capabilities: wire::SUPPORTED_CAPABILITIES,
        connection_nonce: [0; remote_wire::NONCE_LEN],
        forward_agent: false,
    };
    hello.validate()?;
    getrandom::fill(&mut hello.connection_nonce)
        .map_err(|error| anyhow::anyhow!("obtaining remote handshake nonce: {error}"))?;
    Ok(PreparedNative { exec, hello, fence })
}

#[derive(Clone, Copy)]
enum ExecCommand {
    Helper,
    List,
    Notifications,
}

impl ExecCommand {
    fn label(self) -> &'static str {
        match self {
            Self::Helper => "existing-session helper",
            Self::List => "session catalog",
            Self::Notifications => "notification helper",
        }
    }
}

#[derive(Debug)]
struct ExecExit(u32);

impl std::fmt::Display for ExecExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SSH exec exited with status {}", self.0)
    }
}

impl std::error::Error for ExecExit {}

struct PreparedExec {
    command: String,
    pin: HostPin,
    kind: ExecCommand,
}

fn prepare_exec(config: &Config, pin: &HostPin, kind: ExecCommand) -> Result<PreparedExec> {
    let command = exec_command(&config.remote_bkpr_bin, kind)?;
    ensure!(!config.username.is_empty(), "SSH username is empty");
    Ok(PreparedExec {
        command,
        pin: *pin,
        kind,
    })
}

struct SshExec {
    ssh: client::Handle<PinnedHost>,
    channel: Channel<client::Msg>,
    owned: AbortSocket,
}

async fn connect_ssh<H: client::Handler<Error = anyhow::Error> + Send + 'static>(
    address: &SshAddress,
    handler: H,
    bounded_channel: bool,
) -> Result<(client::Handle<H>, AbortSocket)> {
    let socket = address
        .connect()
        .await
        .context("connecting to SSH address")?;
    socket.set_nodelay(true)?;
    let socket = socket.into_std()?;
    let owned = AbortSocket(socket.try_clone()?);
    let mut ssh_config = client::Config {
        preferred: russh::Preferred {
            key: std::borrow::Cow::Borrowed(&[keys::Algorithm::Ed25519]),
            ..Default::default()
        },
        ..Default::default()
    };
    if bounded_channel {
        // The byte budgets in the collector also apply to messages read before
        // completion. Keep Russh's separately queued payloads bounded.
        ssh_config.channel_buffer_size = 1;
        ssh_config.window_size = 64 * 1024;
        ssh_config.maximum_packet_size = 16 * 1024;
    }
    let ssh =
        client::connect_stream(Arc::new(ssh_config), TcpStream::from_std(socket)?, handler).await?;
    Ok((ssh, owned))
}

async fn connect_pinned(
    address: &SshAddress,
    pin: HostPin,
    exit: Option<oneshot::Sender<Result<()>>>,
    bounded_channel: bool,
) -> Result<(client::Handle<PinnedHost>, AbortSocket)> {
    connect_ssh(address, PinnedHost { pin, exit }, bounded_channel)
        .await
        .map_err(|error| {
            if matches!(
                error.downcast_ref::<russh::Error>(),
                Some(
                    russh::Error::UnknownKey
                        | russh::Error::WrongServerSig
                        | russh::Error::NoCommonAlgo { .. }
                )
            ) {
                error.context(AuthorityChanged("Could not verify the pinned SSH host"))
            } else {
                error
            }
        })
        .context("negotiating pinned SSH connection")
}

async fn open_exec(
    config: &Config,
    identity: &UserIdentity,
    PreparedExec { command, pin, kind }: PreparedExec,
    exit: Option<oneshot::Sender<Result<()>>>,
) -> Result<SshExec> {
    let bounded_channel = matches!(kind, ExecCommand::List | ExecCommand::Notifications);
    let (mut ssh, owned) = connect_pinned(&config.address, pin, exit, bounded_channel).await?;
    authenticate(&mut ssh, &config.username, identity)
        .await
        .map_err(|error| {
            if matches!(
                error.downcast_ref::<russh::Error>(),
                Some(
                    russh::Error::NotAuthenticated
                        | russh::Error::UnsupportedAuthMethod
                        | russh::Error::NoAuthMethod
                        | russh::Error::RequestDenied
                )
            ) {
                error.context(AuthorityChanged("SSH user authentication rejected"))
            } else {
                error
            }
        })?;
    let channel = open_exec_channel(&ssh, command, kind.label()).await?;
    Ok(SshExec {
        ssh,
        channel,
        owned,
    })
}

async fn open_exec_channel(
    ssh: &client::Handle<PinnedHost>,
    command: impl Into<Vec<u8>>,
    label: &str,
) -> Result<Channel<client::Msg>> {
    let mut channel = ssh
        .channel_open_session()
        .await
        .map_err(|error| {
            if matches!(
                error,
                russh::Error::ChannelOpenFailure(ChannelOpenFailure::AdministrativelyProhibited)
            ) {
                anyhow::Error::new(error).context(AuthorityChanged("SSH exec channel rejected"))
            } else {
                anyhow::Error::new(error)
            }
        })
        .context("opening SSH exec channel")?;
    channel
        .exec(true, command)
        .await
        .with_context(|| format!("requesting {label}"))?;
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Success) => break,
            // OpenSSH can expand the newly opened channel's send window
            // while processing the exec request, before its reply.
            Some(ChannelMsg::WindowAdjusted { .. }) => {}
            Some(ChannelMsg::Failure) => {
                return Err(AuthorityChanged("SSH exec request rejected").into());
            }
            None | Some(ChannelMsg::Close | ChannelMsg::Eof) => {
                bail!("SSH channel closed before {label} exec reply")
            }
            Some(message) => bail!(
                "unexpected SSH channel message before {label} exec reply: {:?}",
                std::mem::discriminant(&message)
            ),
        }
    }
    Ok(channel)
}

async fn disconnect_ssh(ssh: client::Handle<PinnedHost>) -> Result<()> {
    ssh.disconnect(Disconnect::ByApplication, "", "")
        .await
        .context("disconnecting SSH")?;
    // Russh may report channel teardown after the disconnect request. Callers
    // invoke this only after the clean command exit has been confirmed.
    match ssh.await {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.downcast_ref::<russh::Error>(),
                Some(russh::Error::Disconnect)
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error).context("waiting for SSH disconnect"),
    }
}

async fn exchange<T>(
    config: &Config,
    identity: &UserIdentity,
    PreparedNative { exec, hello, fence }: PreparedNative<'_>,
    shutdown_timeout: Option<Duration>,
    work: impl AsyncFnOnce(&mut NativeClient<'_>, &mut NativeStream) -> Result<T>,
) -> Result<(SessionInfo, T)> {
    let (exit, helper_exit) = oneshot::channel();
    let SshExec {
        ssh,
        channel,
        owned: _owned,
    } = open_exec(config, identity, exec, Some(exit)).await?;

    let mut mux_config = yamux::Config::default();
    mux_config
        .set_max_num_streams(8)
        .set_max_connection_receive_window(Some(4 * 1024 * 1024))
        .set_read_after_close(false);
    let (mut read, write) = channel.split();
    let (open, requests) = mpsc::channel(1);
    let mut workers = JoinSet::new();
    workers.spawn(async move {
        // Borrow the reader so Yamux EOF does not close the SSH channel
        // before OpenSSH has delivered the helper's exit-status message.
        let io = tokio::io::join(read.make_reader(), write.make_writer()).compat();
        let mux = yamux::Connection::new(io, mux_config, yamux::Mode::Client);
        drive_mux(mux, requests).await
    });
    let (mut control, session, result) = tokio::select! {
        biased;
        result = with_registration(&open, hello, fence, shutdown_timeout, work) => result?,
        finished = workers.join_next() => {
            finished.context("missing SSH multiplexer driver")??.context("SSH multiplexer failed")?;
            bail!("SSH multiplexer stopped before native detach");
        }
    };
    during_shutdown(shutdown_timeout, async {
        send_control(&mut control, Control::Close)
            .await
            .context("closing the Bkpr helper lease")?;
        // Yamux flush is only local queueing; the helper's SSH exit status
        // confirms it consumed Close, not just that we queued it.
        helper_exit
            .await
            .context("missing Bkpr helper exit status")??;
        disconnect_ssh(ssh).await
    })
    .await?;
    Ok((session, result))
}

async fn authenticate(
    ssh: &mut client::Handle<PinnedHost>,
    username: &str,
    identity: &UserIdentity,
) -> Result<()> {
    if let UserKey::VisitPassword(password) = &identity.key {
        return password.authenticate(ssh, username).await;
    }
    check_auth(
        authenticate_publickey(ssh, username, identity).await?,
        "SSH public-key authentication rejected",
    )
}

fn check_auth(authenticated: client::AuthResult, refusal: &'static str) -> Result<()> {
    let client::AuthResult::Failure {
        remaining_methods,
        partial_success,
    } = authenticated
    else {
        return Ok(());
    };
    let refused = AuthorityChanged(refusal);
    if !partial_success && remaining_methods.contains(&MethodKind::Password) {
        return Err(anyhow::Error::new(SshPasswordAvailable).context(refused));
    }
    Err(refused.into())
}

async fn authenticate_password(
    ssh: &mut client::Handle<PinnedHost>,
    username: &str,
    mut password: Zeroizing<String>,
) -> Result<()> {
    // Russh moves the String into its password auth method, whose Drop
    // implementation zeroizes it. No shell, diagnostics or persistence.
    let authenticated = ssh
        .authenticate_password(username, std::mem::take(&mut *password))
        .await
        .context("SSH password authentication did not complete")?;
    check_auth(authenticated, "SSH password authentication rejected")
}

fn load_file_key(identity: &UserIdentity, path: &Path) -> Result<keys::PrivateKey> {
    let key = keys::load_secret_key(path, None)
        .context(AuthorityChanged("reading explicit SSH private key"))?;
    ensure!(
        key.algorithm() == keys::Algorithm::Ed25519,
        AuthorityChanged("SSH private key must be Ed25519")
    );
    identity.check(key.public_key())?;
    Ok(key)
}

async fn load_p256_signer<'a>(
    identity: &UserIdentity,
    secure: &'a Arc<dyn SecureSigner>,
) -> Result<(keys::PublicKey, P256SshSigner<'a>)> {
    let provider = Arc::clone(secure);
    let key = run_secure_job(move || {
        let spki = provider
            .public_key_spki_der()
            .context(AuthorityChanged("loading secure SSH identity"))?;
        p256_verifying_key(&spki).context(AuthorityChanged("invalid secure SSH identity"))
    })
    .await?;
    let public_key = p256_ssh_key(&key);
    identity.check(&public_key)?;
    Ok((public_key, P256SshSigner { secure, key }))
}

async fn authenticate_publickey(
    ssh: &mut client::Handle<PinnedHost>,
    username: &str,
    identity: &UserIdentity,
) -> Result<client::AuthResult> {
    match &identity.key {
        UserKey::Ed25519File(path) | UserKey::PinnedFile(path, _) => {
            let private_key = load_file_key(identity, path)?;
            ssh.authenticate_publickey(
                username,
                keys::PrivateKeyWithHashAlg::new(Arc::new(private_key), None),
            )
            .await
            .context("authenticating with the explicit SSH private key")
        }
        UserKey::SecureSigner(secure) => {
            let (public_key, mut signer) = load_p256_signer(identity, secure).await?;
            // Russh's hash argument selects RSA variants; nistp256 fixes SHA-256.
            ssh.authenticate_publickey_with(username, public_key, None, &mut signer)
                .await
                .context("authenticating with the secure SSH signer")
        }
        UserKey::VisitPassword(_) => bail!("A password visit has no SSH device key"),
    }
}

type SecureJob = Box<dyn FnOnce() + Send>;

// Keystore calls may outlive their exchange. A process-owned worker keeps
// job runtime teardown independent, with at most one call and one queued job.
static SECURE_WORKER: LazyLock<std::io::Result<mpsc::Sender<SecureJob>>> = LazyLock::new(|| {
    let (jobs, mut queued) = mpsc::channel::<SecureJob>(1);
    std::thread::Builder::new()
        .name("bkpr-ssh-sign".into())
        .spawn(move || {
            while let Some(job) = queued.blocking_recv() {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
            }
        })?;
    Ok(jobs)
});

async fn run_secure_job<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let jobs = SECURE_WORKER
        .as_ref()
        .context("starting secure SSH identity worker")?;
    let slot = jobs
        .reserve()
        .await
        .context("secure SSH identity worker stopped")?;
    let (complete, result) = oneshot::channel();
    slot.send(Box::new(move || {
        if !complete.is_closed() {
            let _ = complete.send(work());
        }
    }));
    result
        .await
        .context("secure SSH identity worker did not return a result")?
}

struct P256SshSigner<'a> {
    secure: &'a Arc<dyn SecureSigner>,
    key: VerifyingKey,
}

impl russh::Signer for P256SshSigner<'_> {
    type Error = anyhow::Error;

    async fn auth_sign(
        &mut self,
        _: &keys::agent::AgentIdentity,
        _: Option<keys::HashAlg>,
        message: Vec<u8>,
    ) -> Result<Vec<u8>> {
        let (mut message, signature) = self.sign_verified(message).await?;
        // Russh expects the original transcript with one SSH string appended.
        keys::ssh_key::Signature::try_from(signature)?.encode_prefixed(&mut message)?;
        Ok(message)
    }
}

impl P256SshSigner<'_> {
    async fn sign_verified(&self, message: Vec<u8>) -> Result<(Vec<u8>, Signature)> {
        let secure = Arc::clone(self.secure);
        let (message, der) = run_secure_job(move || {
            let der = secure
                .sign_p256_der(&message)
                .context(AuthorityChanged("signing SSH user authentication"))?;
            Ok((message, der))
        })
        .await?;
        let signature = Signature::from_der(&der)
            .context(AuthorityChanged("decoding P-256 SSH signature DER"))?;
        self.key
            .verify(&message, &signature)
            .context(AuthorityChanged(
                "SSH signature does not match the advertised P-256 identity",
            ))?;
        Ok((message, signature))
    }
}

async fn during_shutdown<T>(
    deadline: Option<Duration>,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    if let Some(deadline) = deadline {
        timeout(deadline, work)
            .await
            .context("foreground SSH shutdown deadline expired")?
    } else {
        work.await
    }
}

// Russh drives its socket in a task. Shut it down synchronously on cancellation
// even if the SSH handshake had not yet returned a session handle.
struct AbortSocket(std::net::TcpStream);

impl Drop for AbortSocket {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

struct ObserveHost(Option<oneshot::Sender<keys::PublicKey>>);

impl client::Handler for ObserveHost {
    type Error = anyhow::Error;

    async fn check_server_key(&mut self, received: &keys::PublicKeyOrCertificate) -> Result<bool> {
        let keys::PublicKeyOrCertificate::PublicKey { key, .. } = received else {
            bail!("SSH host certificates are not supported");
        };
        HostPin::from_key(key)?;
        let sender = self.0.take().context("SSH host key was already observed")?;
        sender
            .send(key.clone())
            .map_err(|_| anyhow::anyhow!("SSH host key discovery cancelled"))?;
        Ok(true)
    }
}

struct PinnedHost {
    pin: HostPin,
    exit: Option<oneshot::Sender<Result<()>>>,
}

impl client::Handler for PinnedHost {
    type Error = anyhow::Error;

    async fn check_server_key(&mut self, received: &keys::PublicKeyOrCertificate) -> Result<bool> {
        ensure!(
            matches!(received, keys::PublicKeyOrCertificate::PublicKey { key, .. } if key.key_data().ed25519() == Some(&self.pin.0)),
            AuthorityChanged("SSH host key pin mismatch")
        );
        Ok(true)
    }

    async fn exit_status(
        &mut self,
        _: SshChannelId,
        status: u32,
        _: &mut client::Session,
    ) -> Result<()> {
        if let Some(exit) = self.exit.take() {
            let _ = exit.send(if status == 0 {
                Ok(())
            } else {
                Err(anyhow::anyhow!("Bkpr helper exited with status {status}"))
            });
        }
        Ok(())
    }

    async fn exit_signal(
        &mut self,
        _: SshChannelId,
        _: Sig,
        _: bool,
        _: &str,
        _: &str,
        _: &mut client::Session,
    ) -> Result<()> {
        if let Some(exit) = self.exit.take() {
            let _ = exit.send(Err(anyhow::anyhow!("Bkpr helper terminated by a signal")));
        }
        Ok(())
    }

    async fn channel_close(&mut self, _: SshChannelId, _: &mut client::Session) -> Result<()> {
        if let Some(exit) = self.exit.take() {
            let _ = exit.send(Err(anyhow::anyhow!(
                "SSH channel closed before helper exit status"
            )));
        }
        Ok(())
    }
}

fn validate_remote_bkpr_bin(executable: &str) -> Result<()> {
    ensure!(
        executable == DEFAULT_REMOTE_BKPR_BIN
            || (Path::new(executable).is_absolute() && !executable.chars().any(char::is_control)),
        "remote_bkpr_bin must be 'bkpr' or an absolute path without control characters"
    );
    Ok(())
}

fn exec_command(executable: &str, kind: ExecCommand) -> Result<String> {
    validate_remote_bkpr_bin(executable)?;
    // Match the native helper's POSIX single-quote convention. Session names
    // travel only in Hello, never in the remote shell command.
    let mut command = String::with_capacity(executable.len() + 31);
    command.push_str("exec '");
    for ch in executable.chars() {
        if ch == '\'' {
            command.push_str("'\\''");
        } else {
            command.push(ch);
        }
    }
    command.push_str(match kind {
        ExecCommand::Helper => "' __remote-helper --stdio",
        ExecCommand::List => "' list",
        ExecCommand::Notifications => "' __remote-notifications --stdio",
    });
    Ok(command)
}

type Open = oneshot::Sender<yamux::Stream>;

async fn drive_mux(
    mut mux: yamux::Connection<impl futures::io::AsyncRead + futures::io::AsyncWrite + Unpin>,
    mut opens: mpsc::Receiver<Open>,
) -> Result<()> {
    let mut pending = None;
    loop {
        tokio::select! {
            open = opens.recv(), if pending.is_none() => {
                let Some(open) = open else { return Ok(()); };
                pending = Some(open);
            }
            opened = poll_fn(|cx| {
                match mux.poll_next_inbound(cx) {
                    Poll::Ready(Some(Ok(_))) => return Poll::Ready(Err(anyhow::anyhow!("helper opened an unsolicited Yamux stream"))),
                    Poll::Ready(Some(Err(error))) => return Poll::Ready(Err(error.into())),
                    Poll::Ready(None) => return Poll::Ready(Err(anyhow::anyhow!("helper closed Yamux transport"))),
                    Poll::Pending => {}
                }
                if pending.is_some() {
                    mux.poll_new_outbound(cx).map(|result| result.map_err(Into::into))
                } else {
                    Poll::Pending
                }
            }) => {
                let stream = opened?;
                if let Some(reply) = pending.take() {
                    let _ = reply.send(stream);
                }
            }
        }
    }
}

async fn open_stream(opens: &mpsc::Sender<Open>) -> Result<yamux::Stream> {
    let (reply, stream) = oneshot::channel();
    opens.send(reply).await.context("Yamux driver is closed")?;
    stream.await.context("Yamux stream open abandoned")
}

type NativeStream = tokio_util::compat::Compat<yamux::Stream>;

async fn with_registration<T>(
    opens: &mpsc::Sender<Open>,
    hello: Hello,
    fence: Option<SessionFence<'_>>,
    shutdown_timeout: Option<Duration>,
    work: impl AsyncFnOnce(&mut NativeClient<'_>, &mut NativeStream) -> Result<T>,
) -> Result<(NativeStream, SessionInfo, T)> {
    let mut control = open_stream(opens).await?.compat();
    let hello = Control::Hello(hello);
    let mut codec = remote_wire::Codec::new();
    send_control_frame(&mut control, codec.encode(&hello)?)
        .await
        .context("sending Bkpr Hello")?;
    let welcome = match recv_control(&mut control)
        .await
        .context("reading Bkpr Welcome")?
    {
        Control::Welcome(welcome) => welcome,
        Control::Failure(failure) => {
            return Err(SessionRefused {
                message: failure.message,
                helper_family: failure.incompatible_native_family,
            }
            .into());
        }
        _ => bail!("remote helper did not return Welcome"),
    };
    let Control::Hello(hello) = hello else {
        unreachable!()
    };
    welcome.validate_for(&hello).context(AuthorityChanged(
        "remote helper did not confirm the requested session",
    ))?;
    let session = &welcome.session;
    if let Some(fence) = fence {
        fence.check(session)?;
    }
    let result = under_lease(&mut control, &welcome, async {
        let mut lifetime = open_stream(opens).await?.compat();
        let mut codec = wire::Codec::new().with_authority_failures();
        let mut framed = Vec::new();
        let register = Request::new(Operation::ClientRegister {
            session_id: session.session_id.clone(),
            daemon_id: session.daemon_id.clone(),
            session_instance_id: session.session_instance_id.clone(),
        });
        let registered: Registration = serde_json::from_value(control_payload(
            native_request(
                &mut lifetime,
                codec.encode_request(&register)?,
                &mut framed,
                MAX_ACK,
            )
            .await
            .context("registering exact native session")?,
        )?)
        .context("decoding native registration")?;
        ensure!(
            registered.session == *session,
            AuthorityChanged("native session changed during registration")
        );
        let authority = registered.client;
        ensure!(
            !authority.client_id.is_empty() && !authority.token.is_empty(),
            "native authority was empty"
        );

        let mut client = NativeClient {
            opens,
            codec,
            framed,
            authority: &authority,
        };
        let activated = control_payload(
            client
                .request(
                    &Operation::ClientActivate {
                        detach_others: false,
                        agent_socket: None,
                        widgets: false,
                    },
                    MAX_ACK,
                )
                .await
                .context("activating native attachment")?,
        )?;
        ensure!(
            activated.get("activated").and_then(Value::as_bool) == Some(true),
            "missing native activation receipt"
        );
        let result = work(&mut client, &mut lifetime).await?;
        during_shutdown(shutdown_timeout, async {
            let detached = control_payload(
                client
                    .request(&Operation::ClientDetach, MAX_ACK)
                    .await
                    .context("detaching native attachment")?,
            )?;
            ensure!(
                detached.get("detached").and_then(Value::as_bool) == Some(true),
                "missing native detach receipt"
            );
            Ok(())
        })
        .await?;
        drop(lifetime);
        Ok(result)
    })
    .await?;
    Ok((control, welcome.session, result))
}

async fn inspect(
    client: &mut NativeClient<'_>,
    pane: Option<String>,
) -> Result<(Value, Option<PaneSample>)> {
    let inspect = control_payload(
        client
            .request(&Operation::Inspect, MAX_METADATA)
            .await
            .context("inspecting native session metadata")?,
    )?;
    ensure!(
        inspect.get("registry").is_some_and(Value::is_object),
        "missing native registry metadata"
    );
    let pane = if let Some(pane_id) = pane {
        let payload = client
            .pane(&pane_id, PaneRequest::Inspect, wire::MAX_RESPONSE)
            .await
            .context("inspecting native pane scene")?;
        Some(pane_sample(pane_id, payload)?)
    } else {
        None
    };
    Ok((inspect, pane))
}

fn pane_sample(pane_id: String, payload: Payload) -> Result<PaneSample> {
    let Payload::Pane(reply) = payload else {
        bail!("native pane inspection did not return pane metadata");
    };
    let bytes = reply
        .scene
        .context("native pane inspection did not return a canonical scene")?;
    let scene = scene_wire::decode(&bytes).context("decoding canonical pane scene")?;
    let mut scene_revision = 0;
    let mut frame = None;
    scene.apply(&mut scene_revision, &mut frame)?;
    let frame = frame.context("decoded pane scene did not install a frame")?;
    let sample = frame
        .rows
        .iter()
        .take(4)
        .map(|row| {
            let mut text = String::new();
            for cell in row.cells.iter().take(32) {
                if cell.width != 0 {
                    if cell.style.invisible || cell.text.is_empty() {
                        for _ in 0..cell.width {
                            text.push(' ');
                        }
                    } else {
                        text.push_str(&cell.text);
                    }
                }
            }
            text.truncate(text.trim_end_matches(' ').len());
            text
        })
        .collect();
    Ok(PaneSample {
        pane_id,
        scene_revision,
        size: frame.size,
        sample,
    })
}

#[derive(Deserialize)]
struct Registration {
    client: ClientAuthority,
    session: SessionInfo,
}

struct NativeClient<'a> {
    opens: &'a mpsc::Sender<Open>,
    codec: wire::Codec,
    framed: Vec<u8>,
    authority: &'a ClientAuthority,
}

impl<'a> NativeClient<'a> {
    /// Dispatch one bulk admission request and keep its stream positioned for raw I/O.
    async fn request_admission(
        &mut self,
        operation: &Operation,
        limit: usize,
    ) -> Result<(NativeStream, Response)> {
        let mut stream = open_stream(self.opens).await?.compat();
        self.codec.set_authority_failure_support(false);
        let payload = self
            .codec
            .encode_client_request(self.authority, operation)?;
        let response =
            native_response(&mut stream, payload, &mut self.framed, limit, || Ok(())).await?;
        Ok((stream, response))
    }

    fn fork(&self) -> Self {
        Self {
            opens: self.opens,
            codec: wire::Codec::new(),
            framed: Vec::new(),
            authority: self.authority,
        }
    }

    async fn request(&mut self, operation: &Operation, limit: usize) -> Result<Payload> {
        native_payload(self.request_response(operation, limit, || Ok(())).await?)
    }

    async fn request_response(
        &mut self,
        operation: &Operation,
        limit: usize,
        before_write: impl FnOnce() -> Result<()>,
    ) -> Result<Response> {
        let mut stream = self.start_request(operation, before_write).await?;
        read_native_response(&mut stream, limit).await
    }

    async fn start_request(
        &mut self,
        operation: &Operation,
        before_write: impl FnOnce() -> Result<()>,
    ) -> Result<NativeStream> {
        let mut stream = open_stream(self.opens).await?.compat();
        self.write_request_on(&mut stream, operation, before_write)
            .await?;
        Ok(stream)
    }

    async fn write_request_on(
        &mut self,
        stream: &mut (impl AsyncWrite + Unpin),
        operation: &Operation,
        before_write: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        use bkpr_protocol::channels::ChannelRequest;

        self.codec.set_authority_failure_support(matches!(
            operation,
            Operation::Channels {
                request: ChannelRequest::List { .. }
                    | ChannelRequest::History { .. }
                    | ChannelRequest::Subscribe { .. }
            }
        ));
        write_native_request(
            stream,
            self.codec
                .encode_client_request(self.authority, operation)?,
            &mut self.framed,
            before_write,
        )
        .await
    }

    async fn pane(&mut self, pane_id: &str, request: PaneRequest, limit: usize) -> Result<Payload> {
        self.request(
            &Operation::Pane {
                pane_id: pane_id.to_owned(),
                request,
            },
            limit,
        )
        .await
    }
}

async fn native_request(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    payload: &[u8],
    framed: &mut Vec<u8>,
    limit: usize,
) -> Result<Payload> {
    native_payload(native_response(stream, payload, framed, limit, || Ok(())).await?)
}

async fn native_response(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    payload: &[u8],
    framed: &mut Vec<u8>,
    limit: usize,
    before_write: impl FnOnce() -> Result<()>,
) -> Result<Response> {
    write_native_request(stream, payload, framed, before_write).await?;
    read_native_response(stream, limit).await
}

async fn write_native_request(
    stream: &mut (impl AsyncWrite + Unpin),
    payload: &[u8],
    framed: &mut Vec<u8>,
    before_write: impl FnOnce() -> Result<()>,
) -> Result<()> {
    framed.clear();
    framed.try_reserve_exact(wire::HEADER_LEN + payload.len())?;
    wire::write_frame(framed, Kind::Request, payload)?;
    before_write()?;
    stream.write_all(framed).await?;
    // Do not half-close a native request: the helper interprets request EOF as cancellation.
    stream.flush().await.map_err(Into::into)
}

async fn read_native_response(
    stream: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> Result<Response> {
    let mut header = [0; wire::HEADER_LEN];
    stream.read_exact(&mut header).await?;
    let length = wire::frame_payload_len(&header, Kind::Response, limit)?;
    let mut payload = vec![0; length];
    stream.read_exact(&mut payload).await?;
    wire::decode_response_owned(payload)
}

#[derive(Debug)]
struct NativeRejection {
    failure: Option<bkpr_protocol::RequestFailure>,
    diagnostic: Option<String>,
}

impl fmt::Display for NativeRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "native request failed: {:?}",
            self.diagnostic.as_deref().unwrap_or("no diagnostic")
        )
    }
}

impl std::error::Error for NativeRejection {}

impl NativeRejection {
    fn is_busy(error: &anyhow::Error) -> bool {
        error.downcast_ref::<Self>().is_some_and(|rejection| {
            matches!(
                rejection.failure,
                Some(bkpr_protocol::RequestFailure::Busy { .. })
            )
        })
    }
}

fn rejected_native_authority(
    failure: Option<&bkpr_protocol::RequestFailure>,
) -> Option<AuthorityChanged> {
    use bkpr_protocol::{RequestAuthorityLoss, RequestFailure};
    Some(AuthorityChanged(match failure? {
        RequestFailure::SessionClosing { .. } => "native session is closing",
        RequestFailure::AuthorityChanged {
            reason: RequestAuthorityLoss::AttachmentRetired,
        } => "native attachment was revoked",
        RequestFailure::AuthorityChanged {
            reason: RequestAuthorityLoss::SessionIdentityMismatch,
        } => "native session changed during registration",
        RequestFailure::Busy { .. } | RequestFailure::ManagedLaunchRejected { .. } => return None,
    }))
}

fn native_payload(response: Response) -> Result<Payload> {
    if !response.ok {
        ensure!(
            response.result.is_none(),
            "contradictory native failure receipt"
        );
        let authority = rejected_native_authority(response.failure.as_ref());
        let error = anyhow::Error::new(NativeRejection {
            failure: response.failure,
            diagnostic: response.error,
        });
        return Err(if let Some(authority) = authority {
            error.context(authority)
        } else {
            error
        });
    }
    ensure!(
        response.error.is_none() && response.failure.is_none(),
        "contradictory native success receipt"
    );
    response
        .result
        .context("native response omitted its payload")
}

fn control_payload(payload: Payload) -> Result<Value> {
    match payload {
        Payload::Control(value) => Ok(value),
        _ => bail!("native request did not return control metadata"),
    }
}

async fn under_lease<T>(
    control: &mut (impl AsyncRead + AsyncWrite + Unpin),
    welcome: &Welcome,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    let heartbeat = Duration::from_millis(welcome.heartbeat_interval_ms.into());
    let lease = Duration::from_millis(welcome.lease_timeout_ms.into());
    let mut ticks = interval_at(Instant::now() + heartbeat, heartbeat);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut sequence = 0;
    tokio::pin!(work);
    loop {
        tokio::select! {
            result = &mut work => return result,
            _ = ticks.tick() => {
                sequence += 1;
                // Finish each round trip before returning so Close never follows
                // a partially written heartbeat on the same stream.
                timeout(lease, async {
                    send_control(control, Control::Ping { sequence }).await?;
                    ensure!(recv_control(control).await? == (Control::Pong { sequence }), "invalid remote heartbeat reply");
                    Ok::<_, anyhow::Error>(())
                }).await.context("remote heartbeat deadline expired")??;
            }
        }
    }
}

async fn recv_control(stream: &mut (impl AsyncRead + Unpin)) -> Result<Control> {
    let mut header = [0; remote_wire::HEADER_LEN];
    stream.read_exact(&mut header).await?;
    let mut payload = vec![0; remote_wire::frame_payload_len(&header)?];
    stream.read_exact(&mut payload).await?;
    remote_wire::decode(&payload)
}

async fn send_control(stream: &mut (impl AsyncWrite + Unpin), control: Control) -> Result<()> {
    let mut codec = remote_wire::Codec::new();
    send_control_frame(stream, codec.encode(&control)?).await
}

async fn send_control_frame(stream: &mut (impl AsyncWrite + Unpin), payload: &[u8]) -> Result<()> {
    stream
        .write_all(&remote_wire::encode_frame(payload)?)
        .await?;
    stream.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::{
        ecdsa::{SigningKey, signature::Signer as _},
        pkcs8::EncodePublicKey as _,
    };
    use russh::server;
    use std::{
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering::Relaxed},
        },
        thread::{self, ThreadId},
    };
    use tokio::{net::TcpListener, task::JoinHandle};

    #[test]
    fn password_option_requires_explicit_non_partial_password_advertisement() {
        for (methods, partial_success, available) in [
            (
                &[MethodKind::PublicKey, MethodKind::Password][..],
                false,
                true,
            ),
            (&[MethodKind::Password][..], true, false),
            (&[MethodKind::KeyboardInteractive][..], false, false),
            (&[][..], false, false),
        ] {
            let error = check_auth(
                client::AuthResult::Failure {
                    remaining_methods: methods.into(),
                    partial_success,
                },
                "SSH public-key authentication rejected",
            )
            .unwrap_err();
            assert!(error.is::<AuthorityChanged>());
            assert_eq!(error.is::<SshPasswordAvailable>(), available);
        }
    }

    #[test]
    fn retiring_a_password_visit_clears_its_only_retained_credential() {
        let identity = UserIdentity::password_for_visit("fixture".into()).unwrap();
        let UserKey::VisitPassword(visit) = &identity.key else {
            panic!("expected visit password identity");
        };
        assert!(visit.credential.lock().unwrap().is_some());
        identity.retire_password_visit();
        assert!(visit.credential.lock().unwrap().is_none());
    }

    #[test]
    fn helper_uses_existing_session_mode_and_quotes_only_the_path() {
        assert_eq!(
            exec_command("/a b/c'd;$HOME", ExecCommand::Helper).unwrap(),
            "exec '/a b/c'\\''d;$HOME' __remote-helper --stdio"
        );
        assert!(exec_command("relative/bkpr", ExecCommand::Helper).is_err());
        assert!(exec_command("/no\nnewline", ExecCommand::Helper).is_err());
    }

    #[test]
    fn list_exec_quotes_the_path_and_passes_only_the_fixed_subcommand() {
        assert_eq!(
            exec_command("/a b/c'd;$HOME", ExecCommand::List).unwrap(),
            "exec '/a b/c'\\''d;$HOME' list"
        );
        assert!(exec_command("relative/bkpr", ExecCommand::List).is_err());
        assert!(exec_command("/no\nnewline", ExecCommand::List).is_err());
        assert_eq!(
            exec_command("bkpr", ExecCommand::List).unwrap(),
            "exec 'bkpr' list"
        );
        assert!(exec_command("./bkpr", ExecCommand::List).is_err());
        assert!(exec_command("bkpr-dev", ExecCommand::List).is_err());
    }

    #[test]
    fn ssh_address_parses_dns_and_ip_without_resolving() {
        for (input, display, wire) in [
            ("localhost:22", "localhost", "localhost"),
            ("my-host.Example.", "my-host.example.", "my-host.example."),
            (
                "my-host.example.:2222",
                "my-host.example.:2222",
                "my-host.example.:2222",
            ),
            ("127.0.0.1", "127.0.0.1", "127.0.0.1:22"),
            ("::1", "::1", "[::1]:22"),
            ("[::1]:65535", "[::1]:65535", "[::1]:65535"),
            ("2001:db8::2222", "2001:db8::2222", "[2001:db8::2222]:22"),
        ] {
            let address: SshAddress = input.parse().unwrap();
            assert_eq!(address.to_string(), display);
            assert_eq!(serde_json::to_value(&address).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<SshAddress>(wire.into()).unwrap(),
                address
            );
        }
        for input in [
            "",
            "a..b",
            "-host",
            "host-",
            "ho_st",
            "høst",
            " host",
            "host/path",
            "ssh://host:22",
            "user@host",
            "host:0",
            "host:65536",
            "host:+22",
            "host:",
            "127.1",
            "0177.0.0.1",
            "0x7f.0.0.1",
            "999.1.1.1",
            "127.0.0.1:0",
            "[::1]:0",
            "[::1",
            "[127.0.0.1]",
            "2001:db8::1:65535",
        ] {
            assert!(input.parse::<SshAddress>().is_err(), "accepted {input:?}");
        }
    }

    #[tokio::test]
    async fn discovery_over_dns_closes_before_auth_and_fresh_connection_checks_accepted_key() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = Config {
            address: format!("localhost:{}", listener.local_addr().unwrap().port())
                .parse()
                .unwrap(),
            username: "fixture".into(),
            remote_bkpr_bin: "bkpr".into(),
        };
        let key = ed25519_test_key(3);
        let expected = key.public_key().clone();
        let requests = Arc::new(AtomicUsize::new(0));
        let server_requests = requests.clone();
        let server = tokio::spawn(async move {
            for key in [key, ed25519_test_key(4)] {
                let (socket, _) = listener.accept().await.unwrap();
                let settings = Arc::new(server::Config {
                    keys: vec![key],
                    ..Default::default()
                });
                let running =
                    server::run_stream(settings, socket, PreAuthServer(server_requests.clone()))
                        .await
                        .unwrap();
                let _ = running.await;
            }
        });

        let observed = discover_host_key(&config.address).await.unwrap();
        assert_eq!(observed.pin_line, expected.to_openssh().unwrap());
        assert_eq!(
            observed.fingerprint,
            expected.fingerprint(keys::HashAlg::Sha256).to_string()
        );
        let pin =
            HostPin::from_key(&keys::PublicKey::from_openssh(&observed.pin_line).unwrap()).unwrap();
        let signer = Arc::new(TestSigner::new(SignatureKind::Valid));
        let deadline = Duration::from_secs(5);
        let result = timeout(
            deadline,
            open_exec(
                &config,
                &UserIdentity::secure_signer(signer.clone()),
                prepare_exec(&config, &pin, ExecCommand::List).unwrap(),
                None,
            ),
        )
        .await
        .unwrap();
        let Err(error) = result else {
            panic!("rotated SSH key was accepted");
        };
        assert!(error.is::<AuthorityChanged>());
        assert_eq!(signer.loads.load(Relaxed), 0);
        timeout(deadline, server).await.unwrap().unwrap();
        assert_eq!(requests.load(Relaxed), 0);
    }

    #[tokio::test]
    async fn cancelling_host_key_discovery_closes_a_socket_during_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = SshAddress(Address::Socket(listener.local_addr().unwrap()));
        let deadline = Duration::from_secs(5);
        let probe = tokio::spawn(async move { discover_host_key(&address).await });
        let (mut socket, _) = timeout(deadline, listener.accept()).await.unwrap().unwrap();
        let mut ident = [0; 4];
        timeout(deadline, socket.read_exact(&mut ident))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&ident, b"SSH-");
        probe.abort();
        assert!(probe.await.unwrap_err().is_cancelled());
        let mut remaining = Vec::new();
        timeout(deadline, socket.read_to_end(&mut remaining))
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn dispatch_is_possible_even_if_the_request_stream_fails_mid_write() {
        let (mut client, mut peer) = tokio::io::duplex(1);
        let mut codec = wire::Codec::new();
        let request = codec
            .encode_request(&Request::new(Operation::Inspect))
            .unwrap();
        let mut framed = Vec::new();
        let mut dispatch_possible = false;
        let (response, ()) = tokio::join!(
            native_response(&mut client, request, &mut framed, MAX_ACK, || {
                dispatch_possible = true;
                Ok(())
            }),
            async move {
                assert_eq!(peer.read_u8().await.unwrap(), b'B');
                drop(peer);
            }
        );
        assert!(response.is_err());
        assert!(dispatch_possible);
    }

    #[tokio::test]
    async fn native_authority_reply_opt_in_stays_off_pane_writes() {
        use bkpr_protocol::{
            ClipboardResponse,
            channels::{ChannelId, ChannelRequest},
        };

        let (opens, _requests) = mpsc::channel(1);
        let authority = ClientAuthority {
            client_id: "client".into(),
            token: "fixture".into(),
        };
        let mut client = NativeClient {
            opens: &opens,
            codec: wire::Codec::new().with_authority_failures(),
            framed: Vec::new(),
            authority: &authority,
        };

        let read = |request| Operation::Channels { request };
        let pane = |request| Operation::Pane {
            pane_id: "pane".into(),
            request,
        };
        for (operation, opt_in) in [
            (
                read(ChannelRequest::List {
                    workspace_id: "workspace".into(),
                    after: None,
                    limit: 1,
                }),
                true,
            ),
            (
                pane(PaneRequest::Input {
                    view_id: "view".into(),
                    data: b"exact".to_vec(),
                }),
                false,
            ),
            (
                read(ChannelRequest::History {
                    channel_id: ChannelId("desk".into()),
                    before: None,
                    after: None,
                    limit: 1,
                    supports_file_attachments: true,
                    supports_attachment_spans: true,
                    supports_events: true,
                    supports_questions: true,
                }),
                true,
            ),
            (
                pane(PaneRequest::Clipboard {
                    view_id: "view".into(),
                    request_id: "clipboard".into(),
                    response: ClipboardResponse::denied(),
                }),
                false,
            ),
            (
                read(ChannelRequest::Subscribe {
                    channel_id: ChannelId("desk".into()),
                    after: None,
                    limit: 1,
                    wait_ms: 0,
                    supports_questions: true,
                }),
                true,
            ),
        ] {
            let (mut client_io, mut peer) = tokio::io::duplex(MAX_ACK);
            let (response, support) = tokio::join!(
                async {
                    client
                        .write_request_on(&mut client_io, &operation, || Ok(()))
                        .await
                        .unwrap();
                    read_native_response(&mut client_io, MAX_ACK).await
                },
                async {
                    let mut header = [0; wire::HEADER_LEN];
                    peer.read_exact(&mut header).await.unwrap();
                    let size = wire::frame_payload_len(&header, Kind::Request, MAX_ACK).unwrap();
                    let mut body = vec![0; size];
                    peer.read_exact(&mut body).await.unwrap();
                    let (_, support) =
                        wire::decode_request_with_reply_support(&body, &mut |_| Ok(())).unwrap();
                    let mut codec = wire::Codec::new();
                    let body = codec
                        .encode_response(&Response {
                            version: PROTOCOL_VERSION,
                            ok: true,
                            result: Some(Payload::Control(serde_json::json!({}))),
                            error: None,
                            failure: None,
                        })
                        .unwrap();
                    peer.write_all(&wire::encode_frame(Kind::Response, body).unwrap())
                        .await
                        .unwrap();
                    support
                },
            );
            assert!(response.unwrap().ok);
            assert_eq!(support.authority_failure, opt_in);
        }
    }

    #[tokio::test]
    async fn stale_catalog_selections_stop_before_native_registration() {
        for (fence, diagnostic) in [
            (
                SessionFence {
                    session_id: "other-session",
                    daemon_id: "daemon",
                    session_instance_id: None,
                },
                "selected session identity changed",
            ),
            (
                SessionFence {
                    session_id: "session",
                    daemon_id: "older-daemon",
                    session_instance_id: None,
                },
                "selected session identity changed",
            ),
            (
                SessionFence {
                    session_id: "session",
                    daemon_id: "daemon",
                    session_instance_id: Some("older-instance"),
                },
                "selected session instance changed",
            ),
        ] {
            let hello = Hello {
                session_name: "selected".into(),
                native_family: PROTOCOL_VERSION,
                required_capabilities: wire::SUPPORTED_CAPABILITIES,
                connection_nonce: [1; remote_wire::NONCE_LEN],
                forward_agent: false,
            };
            let (client_io, server_io) = tokio::io::duplex(16 * 1024);
            let (opens, requests) = mpsc::channel(1);
            let client_mux = yamux::Connection::new(
                client_io.compat(),
                yamux::Config::default(),
                yamux::Mode::Client,
            );
            let result = timeout(Duration::from_secs(5), async {
                tokio::select! {
                    result = with_registration(&opens, hello, Some(fence), None, async |_, _| -> Result<()> {
                        panic!("stale selection reached native work")
                    }) => result,
                    result = drive_mux(client_mux, requests) => panic!("client transport ended: {result:?}"),
                    () = serve_native_registration(server_io, None) => unreachable!(),
                }
            })
            .await
            .expect("stale selection stalled");
            let Err(error) = result else {
                panic!("stale selection registered");
            };
            assert!(error.is::<AuthorityChanged>());
            assert_eq!(error.to_string(), diagnostic);
        }
    }

    #[tokio::test]
    async fn helper_failure_is_a_typed_session_refusal_not_authority_loss() {
        let mismatch = remote_wire::NativeFamilyMismatch {
            client_family: PROTOCOL_VERSION,
            helper_family: NonZeroU32::new(11).unwrap(),
        };
        for (failure, expected_family) in [
            (
                remote_wire::Failure::incompatible(mismatch),
                Some(mismatch.helper_family),
            ),
            (remote_wire::Failure::new("session startup failed"), None),
        ] {
            let expected_message = failure.message.clone();
            let hello = Hello {
                session_name: "selected".into(),
                native_family: PROTOCOL_VERSION,
                required_capabilities: wire::SUPPORTED_CAPABILITIES,
                connection_nonce: [2; remote_wire::NONCE_LEN],
                forward_agent: false,
            };
            let (client_io, server_io) = tokio::io::duplex(16 * 1024);
            let (opens, requests) = mpsc::channel(1);
            let client_mux = yamux::Connection::new(
                client_io.compat(),
                yamux::Config::default(),
                yamux::Mode::Client,
            );
            let result = timeout(Duration::from_secs(5), async {
                tokio::select! {
                    result = with_registration(&opens, hello, Some(SessionFence {
                        session_id: "session",
                        daemon_id: "daemon",
                        session_instance_id: None,
                    }), None, async |_, _| -> Result<()> {
                        panic!("refused session reached native work")
                    }) => result,
                    result = drive_mux(client_mux, requests) => panic!("client transport ended: {result:?}"),
                    () = send_refusal(server_io, failure) => unreachable!(),
                }
            })
            .await
            .expect("refusal stalled");
            let Err(error) = result else {
                panic!("refused session registered");
            };
            assert!(error.is::<SessionRefused>());
            assert!(!error.is::<AuthorityChanged>());
            let refused = error.downcast_ref::<SessionRefused>().unwrap();
            assert_eq!(refused.message, expected_message);
            assert_eq!(refused.helper_family, expected_family);
            assert_eq!(
                refused.to_string(),
                format!("remote helper rejected session: {expected_message}")
            );
        }
    }

    async fn send_refusal(server_io: tokio::io::DuplexStream, failure: remote_wire::Failure) {
        let mut mux = yamux::Connection::new(
            server_io.compat(),
            yamux::Config::default(),
            yamux::Mode::Server,
        );
        let mut control = poll_fn(|cx| mux.poll_next_inbound(cx))
            .await
            .unwrap()
            .unwrap()
            .compat();
        let reply = async {
            let Control::Hello(_) = recv_control(&mut control).await.unwrap() else {
                panic!("expected Hello");
            };
            send_control(&mut control, Control::Failure(failure))
                .await
                .unwrap();
            std::future::pending::<()>().await;
        };
        tokio::select! {
            () = reply => unreachable!(),
            _ = poll_fn(|cx| mux.poll_next_inbound(cx)) => std::future::pending::<()>().await,
        }
    }

    #[tokio::test]
    async fn registration_refusal_needs_typed_authority_after_a_matching_welcome() {
        use bkpr_protocol::{RequestAuthorityLoss, RequestFailure, RequestOutcome};

        for (failure, authority) in [
            (None, None),
            (
                Some(RequestFailure::AuthorityChanged {
                    reason: RequestAuthorityLoss::SessionIdentityMismatch,
                }),
                Some("native session changed during registration"),
            ),
            (
                Some(RequestFailure::SessionClosing {
                    outcome: RequestOutcome::NotDispatched,
                }),
                Some("native session is closing"),
            ),
        ] {
            let response = Response {
                version: PROTOCOL_VERSION,
                ok: false,
                result: None,
                error: Some("session, daemon or session instance identity changed".into()),
                failure,
            };
            let hello = Hello {
                session_name: "selected".into(),
                native_family: PROTOCOL_VERSION,
                required_capabilities: wire::SUPPORTED_CAPABILITIES,
                connection_nonce: [3; remote_wire::NONCE_LEN],
                forward_agent: false,
            };
            let (client_io, server_io) = tokio::io::duplex(16 * 1024);
            let (opens, requests) = mpsc::channel(1);
            let client_mux =
                yamux::Connection::new(client_io.compat(), Default::default(), yamux::Mode::Client);
            let result = timeout(Duration::from_secs(5), async {
                tokio::select! {
                    result = with_registration(&opens, hello, Some(SessionFence {
                        session_id: "session",
                        daemon_id: "daemon",
                        session_instance_id: Some("current-instance"),
                    }), None, async |_, _| -> Result<()> {
                        panic!("refused registration reached native work")
                    }) => result,
                    result = drive_mux(client_mux, requests) => panic!("client transport ended: {result:?}"),
                    () = serve_native_registration(server_io, Some(response)) => unreachable!(),
                }
            }).await.expect("registration refusal stalled");
            let Err(error) = result else {
                panic!("native registration was not refused")
            };
            assert_eq!(
                error
                    .downcast_ref::<AuthorityChanged>()
                    .map(|error| error.0),
                authority
            );
            assert!(!NativeRejection::is_busy(&error));
        }
    }

    async fn serve_native_registration(
        server_io: tokio::io::DuplexStream,
        response: Option<Response>,
    ) {
        let mut mux = yamux::Connection::new(
            server_io.compat(),
            yamux::Config::default(),
            yamux::Mode::Server,
        );
        let mut control = poll_fn(|cx| mux.poll_next_inbound(cx))
            .await
            .unwrap()
            .unwrap()
            .compat();
        let reply = async {
            let Control::Hello(hello) = recv_control(&mut control).await.unwrap() else {
                panic!("expected Hello");
            };
            send_control(
                &mut control,
                Control::Welcome(Welcome {
                    session: SessionInfo {
                        name: hello.session_name,
                        session_id: "session".into(),
                        daemon_id: "daemon".into(),
                        session_instance_id: "current-instance".into(),
                    },
                    connection_nonce: hello.connection_nonce,
                    capabilities: hello.required_capabilities,
                    agent_socket: None,
                    heartbeat_interval_ms: 1000,
                    lease_timeout_ms: 5000,
                }),
            )
            .await
            .unwrap();
            std::future::pending::<()>().await;
        };
        tokio::select! {
            () = reply => unreachable!(),
            stream = poll_fn(|cx| mux.poll_next_inbound(cx)) => {
                let Some(response) = response else {
                    panic!("unexpected native registration stream");
                };
                let mut registration = stream.unwrap().unwrap().compat();
                let reply = async {
                    let mut header = [0; wire::HEADER_LEN];
                    registration.read_exact(&mut header).await.unwrap();
                    let size = wire::frame_payload_len(&header, Kind::Request, MAX_ACK).unwrap();
                    let mut body = vec![0; size];
                    registration.read_exact(&mut body).await.unwrap();
                    let (request, support) = wire::decode_request_with_reply_support(&body, &mut |_| Ok(())).unwrap();
                    assert!(support.authority_failure);
                    assert!(matches!(request.operation, Operation::ClientRegister { session_instance_id, .. } if session_instance_id == "current-instance"));
                    let mut codec = wire::Codec::new();
                    let frame = wire::encode_frame(Kind::Response, codec.encode_response(&response).unwrap()).unwrap();
                    registration.write_all(&frame).await.unwrap();
                    registration.flush().await.unwrap();
                    std::future::pending::<()>().await;
                };
                tokio::select! {
                    () = reply => unreachable!(),
                    _ = poll_fn(|cx| mux.poll_next_inbound(cx)) => std::future::pending::<()>().await,
                }
            },
        }
    }

    #[test]
    fn public_enrollment_line_preserves_the_p256_point() {
        let signing_key = SigningKey::from_slice(&[1; 32]).unwrap();
        let key = signing_key.verifying_key();
        let spki = key.to_public_key_der().unwrap();
        let line = openssh_public_key(spki.as_bytes()).unwrap();
        assert!(line.starts_with("ecdsa-sha2-nistp256 "));
        let decoded = keys::PublicKey::from_openssh(&line).unwrap();
        assert_eq!(
            decoded.key_data().ecdsa().unwrap().as_sec1_bytes(),
            key.to_sec1_point(false).as_bytes()
        );
        assert!(openssh_public_key(&spki.as_bytes()[1..]).is_err());
    }

    #[tokio::test]
    async fn pinned_host_accepts_the_external_p256_signature_packet() {
        let (error, signer, verified) = attempt_secure_auth(SignatureKind::Valid, true).await;
        // The server verifies the entire signed request before permitting a channel.
        // This fixture deliberately provides no session channel or Bkpr helper.
        assert_eq!(error.to_string(), "opening SSH exec channel");
        assert_eq!(signer.loads.load(Relaxed), 1);
        assert_eq!(signer.signatures.load(Relaxed), 1);
        assert_eq!(verified, 1);
    }

    #[tokio::test]
    async fn malformed_or_mismatched_der_is_not_used_for_authentication() {
        for (kind, expected) in [
            (SignatureKind::Malformed, "decoding P-256 SSH signature DER"),
            (
                SignatureKind::WrongKey,
                "SSH signature does not match the advertised P-256 identity",
            ),
        ] {
            let (error, signer, verified) = attempt_secure_auth(kind, true).await;
            assert!(error.is::<AuthorityChanged>());
            assert!(error.chain().any(|cause| cause.to_string() == expected));
            assert_eq!(signer.loads.load(Relaxed), 1);
            assert_eq!(signer.signatures.load(Relaxed), 1);
            assert_eq!(verified, 0);
        }
    }

    #[tokio::test]
    async fn wrong_host_pin_prevents_loading_or_signing_with_the_external_identity() {
        let (error, signer, verified) = attempt_secure_auth(SignatureKind::Valid, false).await;
        assert!(error.is::<AuthorityChanged>());
        assert!(
            error
                .chain()
                .any(|cause| cause.to_string() == "SSH host key pin mismatch")
        );
        assert_eq!(signer.loads.load(Relaxed), 0);
        assert_eq!(signer.signatures.load(Relaxed), 0);
        assert_eq!(verified, 0);
    }

    #[tokio::test]
    async fn cancelled_secure_signing_does_not_hold_job_runtime_or_socket() {
        let (config, pin, verified, server) = start_auth_server(true).await;
        let exec = prepare_exec(&config, &pin, ExecCommand::Helper).unwrap();
        let (started, entered) = oneshot::channel();
        let (release, blocked) = std::sync::mpsc::sync_channel::<()>(0);
        let (cancel, cancelled) = oneshot::channel::<()>();
        let (finished, retired) = oneshot::channel();
        let job = thread::spawn(move || {
            let identity = UserIdentity::secure_signer(Arc::new(TestSigner::new(
                SignatureKind::Blocked(Mutex::new(Some(SigningGate { started, blocked }))),
            )));
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                tokio::select! {
                    biased;
                    _ = cancelled => {},
                    _ = open_exec(&config, &identity, exec, None) => {
                        panic!("SSH authentication completed before cancellation")
                    }
                }
            });
            drop(runtime);
            let _ = finished.send(());
        });

        let deadline = Duration::from_secs(10);
        timeout(deadline, entered)
            .await
            .expect("pinned SSH did not reach signing")
            .unwrap();
        cancel.send(()).unwrap();
        let teardown = timeout(deadline, async {
            retired.await.unwrap();
            server.await.unwrap();
        })
        .await;
        // Release the provider even on the failure path, so the old runtime
        // behavior would fail the assertion without stranding a test worker.
        drop(release);
        job.join().unwrap();
        teardown.expect("cancelled SSH did not retire while signing was blocked");
        assert_eq!(verified.load(Relaxed), 0);
    }

    #[test]
    fn replacing_an_ssh_key_cannot_change_the_identity_of_a_connected_visit() {
        let key = ed25519_test_key(3);
        let replacement = ed25519_test_key(4);
        let identity = UserIdentity::ed25519_file(PathBuf::from("fixture-key"));
        identity.check(key.public_key()).unwrap();
        let failure = identity.check(replacement.public_key()).unwrap_err();
        assert!(failure.is::<AuthorityChanged>());
        identity.check(key.public_key()).unwrap();

        let fresh = UserIdentity::ed25519_file(PathBuf::from("fixture-key"));
        fresh.check(replacement.public_key()).unwrap();

        let restored = UserIdentity::ed25519_file_pinned(
            PathBuf::from("fixture-key"),
            key.public_key().fingerprint(Default::default()).to_string(),
        );
        assert!(
            restored
                .check(replacement.public_key())
                .unwrap_err()
                .is::<AuthorityChanged>()
        );
        restored.check(key.public_key()).unwrap();
    }

    fn ed25519_test_key(seed: u8) -> keys::PrivateKey {
        use keys::ssh_key::private::{Ed25519Keypair, KeypairData};
        keys::PrivateKey::new(
            KeypairData::Ed25519(Ed25519Keypair::from_seed(&[seed; 32])),
            "",
        )
        .unwrap()
    }

    enum SignatureKind {
        Valid,
        Malformed,
        WrongKey,
        Blocked(Mutex<Option<SigningGate>>),
    }

    struct SigningGate {
        started: oneshot::Sender<()>,
        blocked: std::sync::mpsc::Receiver<()>,
    }

    struct TestSigner {
        key: SigningKey,
        kind: SignatureKind,
        io_thread: ThreadId,
        loads: AtomicUsize,
        signatures: AtomicUsize,
    }

    impl TestSigner {
        fn new(kind: SignatureKind) -> Self {
            Self {
                key: SigningKey::from_slice(&[1; 32]).unwrap(),
                kind,
                io_thread: thread::current().id(),
                loads: AtomicUsize::new(0),
                signatures: AtomicUsize::new(0),
            }
        }
    }

    impl SecureSigner for TestSigner {
        fn public_key_spki_der(&self) -> Result<Vec<u8>> {
            assert_ne!(thread::current().id(), self.io_thread);
            self.loads.fetch_add(1, Relaxed);
            Ok(self.key.verifying_key().to_public_key_der()?.into_vec())
        }

        fn sign_p256_der(&self, message: &[u8]) -> Result<Vec<u8>> {
            assert_ne!(thread::current().id(), self.io_thread);
            self.signatures.fetch_add(1, Relaxed);
            let signature: Signature = match &self.kind {
                SignatureKind::Valid => self.key.try_sign(message)?,
                SignatureKind::Malformed => return Ok(vec![0x30, 0x07, 0x02]),
                SignatureKind::WrongKey => SigningKey::from_slice(&[2; 32])?.try_sign(message)?,
                SignatureKind::Blocked(gate) => {
                    let SigningGate { started, blocked } = gate.lock().unwrap().take().unwrap();
                    let _ = started.send(());
                    let _ = blocked.recv();
                    self.key.try_sign(message)?
                }
            };
            Ok(signature.to_der().as_bytes().to_vec())
        }
    }

    struct PreAuthServer(Arc<AtomicUsize>);

    impl server::Handler for PreAuthServer {
        type Error = anyhow::Error;

        async fn auth_none(&mut self, _: &str) -> Result<server::Auth> {
            self.0.fetch_add(1, Relaxed);
            Ok(server::Auth::reject())
        }

        async fn auth_password(&mut self, _: &str, _: &str) -> Result<server::Auth> {
            self.0.fetch_add(1, Relaxed);
            Ok(server::Auth::reject())
        }

        async fn auth_publickey_offered(
            &mut self,
            _: &str,
            _: server::PublicKeyOffer<'_>,
        ) -> Result<server::Auth> {
            self.0.fetch_add(1, Relaxed);
            Ok(server::Auth::reject())
        }

        async fn channel_open_session(
            &mut self,
            _: Channel<server::Msg>,
            _: server::ChannelOpenHandle,
            _: &mut server::Session,
        ) -> Result<()> {
            self.0.fetch_add(1, Relaxed);
            Ok(())
        }
    }

    struct AuthServer(Arc<AtomicUsize>);

    impl server::Handler for AuthServer {
        type Error = anyhow::Error;

        async fn auth_publickey(
            &mut self,
            _: &str,
            _: server::VerifiedPublicKey<'_>,
        ) -> Result<server::Auth> {
            self.0.fetch_add(1, Relaxed);
            Ok(server::Auth::Accept)
        }
    }

    async fn start_auth_server(
        matching_pin: bool,
    ) -> (Config, HostPin, Arc<AtomicUsize>, JoinHandle<()>) {
        let key = ed25519_test_key(3);
        let pin = if matching_pin {
            HostPin::from_key(key.public_key())
        } else {
            HostPin::from_key(ed25519_test_key(4).public_key())
        }
        .unwrap();
        let server_config = Arc::new(server::Config {
            keys: vec![key],
            ..Default::default()
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = Config {
            address: SshAddress(Address::Socket(listener.local_addr().unwrap())),
            username: "fixture".into(),
            remote_bkpr_bin: "/unused".into(),
        };
        let verified = Arc::new(AtomicUsize::new(0));
        let handler = AuthServer(verified.clone());
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            if let Ok(running) = server::run_stream(server_config, socket, handler).await {
                let _ = running.await;
            }
        });
        (config, pin, verified, server)
    }

    async fn attempt_secure_auth(
        kind: SignatureKind,
        matching_pin: bool,
    ) -> (anyhow::Error, Arc<TestSigner>, usize) {
        let (config, pin, verified, server) = start_auth_server(matching_pin).await;
        let signer = Arc::new(TestSigner::new(kind));
        let hello = Hello {
            session_name: "unused".into(),
            native_family: PROTOCOL_VERSION,
            required_capabilities: wire::SUPPORTED_CAPABILITIES,
            connection_nonce: [0; remote_wire::NONCE_LEN],
            forward_agent: false,
        };
        let deadline = Duration::from_secs(10);
        let error = timeout(
            deadline,
            exchange(
                &config,
                &UserIdentity::secure_signer(signer.clone()),
                PreparedNative {
                    exec: prepare_exec(&config, &pin, ExecCommand::Helper).unwrap(),
                    hello,
                    fence: None,
                },
                None,
                async |_, _| -> Result<()> { bail!("unexpected Bkpr helper execution") },
            ),
        )
        .await
        .unwrap()
        .expect_err("fixture has no session channel");
        timeout(deadline, server).await.unwrap().unwrap();
        (error, signer, verified.load(Relaxed))
    }
}
