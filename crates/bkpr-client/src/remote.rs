//! One owned OpenSSH transport to one native session. No reconnect or replay.
use crate::transport::client_lifetime::{ConnectionPurpose, Connector, Lifecycle};
use crate::transport::{Endpoint, RegisteredClient};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{
    PROTOCOL_VERSION, SessionInfo, Size, SpawnDefaults,
    remote_wire::{self, Control, Hello, Welcome},
    wire,
};
use futures::{
    future::poll_fn,
    io::{AsyncRead, AsyncWrite},
};
use std::{
    collections::VecDeque,
    fmt::Write as _,
    io::Read,
    net::Shutdown,
    num::NonZeroU32,
    os::unix::net::UnixStream,
    path::PathBuf,
    pin::Pin,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc as sync,
    },
    task::{Context as TaskContext, Poll},
    thread,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, ReadBuf},
    process::Command,
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
    task::JoinSet,
    time::timeout,
};
use tokio_util::{
    compat::{FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt},
    sync::CancellationToken,
};

const STREAMS: usize = 96;
const RECEIVE_WINDOW: usize = 28 * 1024 * 1024;
const CHUNK: usize = 16 * 1024;
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const BOOTSTRAP_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(45);
const HANDSHAKE_TEARDOWN_GRACE: Duration = Duration::from_secs(2);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(20);
const STDERR_LIMIT: usize = 16 * 1024;
const HEARTBEAT_MS: u32 = 1000;
const LEASE_MS: u32 = 5000;

const ABSENT_SESSION_REASON: &str = "session runtime directory is absent";
const LEGACY_FAMILY_REFUSAL: &str = "unsupported remote native wire family";

/// An SSH family refusal, or an unconfirmed hint from a legacy helper.
#[derive(Debug)]
pub(crate) enum RemoteIncompatibleBuild {
    Refused {
        client_family: u32,
        helper_family: NonZeroU32,
    },
    LegacyHint {
        client_family: u32,
    },
}

impl std::fmt::Display for RemoteIncompatibleBuild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused {
                client_family,
                helper_family,
            } => write!(
                f,
                "Incompatible Bkpr builds over SSH.\nNative protocol: client {client_family}, helper {helper_family}."
            )?,
            Self::LegacyHint { client_family } => write!(
                f,
                "The SSH helper may be incompatible.\nNative protocol: client {client_family}, helper version unknown."
            )?,
        }
        f.write_str("\nUse matching Bkpr builds locally and on the SSH host.")
    }
}

impl std::error::Error for RemoteIncompatibleBuild {}

#[derive(Debug)]
struct NoWelcome;
impl std::fmt::Display for NoWelcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("remote helper closed without sending a Welcome or Failure")
    }
}

impl std::error::Error for NoWelcome {}

/// The selected remote session is absent, rather than merely unreachable.
#[derive(Debug)]
pub(crate) struct RemoteSessionMissing;

#[derive(Debug)]
struct HandshakeInterrupted;

impl std::fmt::Display for RemoteSessionMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("remote session is missing")
    }
}

impl std::error::Error for RemoteSessionMissing {}

impl std::fmt::Display for HandshakeInterrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("remote handshake transport interrupted")
    }
}

/// Literal SSH destination, remote session and connection preferences.
#[derive(Clone, Debug)]
pub struct RemoteTarget {
    /// OpenSSH destination, passed as one argument rather than shell syntax.
    pub destination: String,
    /// Session name resolved by the remote helper.
    pub session_name: String,
    /// Optional remote helper path; defaults to the remote `bkpr` command.
    pub helper: Option<PathBuf>,
    /// Optional local OpenSSH configuration file.
    pub ssh_config: Option<PathBuf>,
    /// Forward the caller's SSH agent into this attachment.
    pub forward_agent: bool,
    /// Request takeover after native client registration.
    pub detach_others: bool,
}

/// Only the remote helper resolves paths. These paths never become caller identity.
pub struct ResolvedSession {
    /// Remote daemon socket, interpreted only on the remote host.
    pub socket: PathBuf,
    /// Authoritative identity returned by the remote helper.
    pub info: SessionInfo,
    /// Remote agent socket offered by the established SSH transport.
    pub agent_socket: Option<PathBuf>,
}

struct OpenPair {
    stream: UnixStream,
    permit: StreamPermit,
    reply: OpenReply,
}

struct StreamPermit {
    _capacity: OwnedSemaphorePermit,
    _display: Option<OwnedSemaphorePermit>,
}

enum OpenReply {
    Blocking(sync::SyncSender<Result<()>>),
    Async(oneshot::Sender<Result<()>>),
}

impl OpenReply {
    fn send(self, result: Result<()>) -> Result<(), Result<()>> {
        match self {
            Self::Blocking(sender) => sender.send(result).map_err(|error| error.0),
            Self::Async(sender) => sender.send(result),
        }
    }

    async fn closed(&mut self) {
        match self {
            Self::Blocking(_) => std::future::pending().await,
            Self::Async(sender) => sender.closed().await,
        }
    }
}

struct RemoteConnector {
    sender: mpsc::Sender<OpenPair>,
    lifetime: Arc<Semaphore>,
    control: Arc<Semaphore>,
    observations: Arc<Semaphore>,
    bulk: Arc<Semaphore>,
    displays: Arc<Semaphore>,
}

impl RemoteConnector {
    async fn reserve(&self, purpose: ConnectionPurpose) -> Result<StreamPermit> {
        let pool = match purpose {
            ConnectionPurpose::Lifetime => &self.lifetime,
            ConnectionPurpose::Control => &self.control,
            ConnectionPurpose::Observation => &self.observations,
            ConnectionPurpose::Bulk => {
                let capacity = self
                    .bulk
                    .clone()
                    .try_acquire_owned()
                    .context("remote bulk streams busy")?;
                return Ok(StreamPermit {
                    _capacity: capacity,
                    _display: None,
                });
            }
            ConnectionPurpose::Display { rebaseline: true } => {
                // The old relay still owns its permits until it observes EOF.
                // Wait for that capacity before creating a replacement stream.
                return timeout(OPEN_TIMEOUT, async {
                    let display = self.displays.clone().acquire_owned().await?;
                    let capacity = self.observations.clone().acquire_owned().await?;
                    Ok(StreamPermit {
                        _capacity: capacity,
                        _display: Some(display),
                    })
                })
                .await
                .context("waiting for remote display rebaseline capacity")?;
            }
            ConnectionPurpose::Display { rebaseline: false } => {
                let display = self
                    .displays
                    .clone()
                    .try_acquire_owned()
                    .context("remote display streams busy")?;
                let capacity = self
                    .observations
                    .clone()
                    .try_acquire_owned()
                    .context("remote observation streams busy")?;
                return Ok(StreamPermit {
                    _capacity: capacity,
                    _display: Some(display),
                });
            }
        };
        let capacity = pool
            .clone()
            .acquire_owned()
            .await
            .context("remote native transport closed")?;
        Ok(StreamPermit {
            _capacity: capacity,
            _display: None,
        })
    }
}

impl Connector for RemoteConnector {
    fn remote(&self) -> bool {
        true
    }
    fn connect(&self, purpose: ConnectionPurpose) -> Result<UnixStream> {
        // Called on request workers: queue fairly without imposing a view limit.
        let permit = futures::executor::block_on(self.reserve(purpose))?;
        let (client, relay) = UnixStream::pair().context("creating remote native socket pair")?;
        socket_bounds(&client)?;
        socket_bounds(&relay)?;
        let cancellation = relay.try_clone()?;
        let (tx, rx) = sync::sync_channel(1);
        self.sender
            .try_send(OpenPair {
                stream: relay,
                permit,
                reply: OpenReply::Blocking(tx),
            })
            .map_err(|_| anyhow::anyhow!("remote connection closed or admission queue full"))?;
        match rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(Ok(())) => Ok(client),
            Ok(Err(error)) => Err(error),
            Err(error) => {
                let _ = cancellation.shutdown(Shutdown::Both);
                Err(error).context("opening remote native stream; request not dispatched")
            }
        }
    }
    fn connect_async<'a>(
        &'a self,
        purpose: ConnectionPurpose,
        cancellation: &'a CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<UnixStream>> + Send + 'a>> {
        Box::pin(async move {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!("remote connection cancelled"),
                result = async {
                    let permit = self.reserve(purpose).await?;
                    let (client, relay) = UnixStream::pair()
                        .context("creating remote native socket pair")?;
                    socket_bounds(&client)?;
                    socket_bounds(&relay)?;
                    let (reply, received) = oneshot::channel();
                    self.sender
                        .try_send(OpenPair {
                            stream: relay,
                            permit,
                            reply: OpenReply::Async(reply),
                        })
                        .map_err(|_| anyhow::anyhow!(
                            "remote connection closed or admission queue full"
                        ))?;
                    timeout(OPEN_TIMEOUT, received)
                        .await
                        .context("opening remote native stream; request not dispatched")?
                        .context("remote stream admission abandoned")??;
                    Ok(client)
                } => result,
            }
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HandshakeMode {
    Existing,
    Bootstrap,
}

impl HandshakeMode {
    fn timeout(self) -> Duration {
        match self {
            Self::Existing => HANDSHAKE_TIMEOUT,
            Self::Bootstrap => BOOTSTRAP_HANDSHAKE_TIMEOUT,
        }
    }

    fn caller_timeout(self) -> Duration {
        self.timeout() + HANDSHAKE_TEARDOWN_GRACE
    }
}

struct TransportStatus {
    mode: HandshakeMode,
    awaiting_startup_receipt: AtomicBool,
    failure: Mutex<Option<anyhow::Error>>,
}

impl TransportStatus {
    fn new(mode: HandshakeMode) -> Self {
        Self {
            mode,
            awaiting_startup_receipt: AtomicBool::new(false),
            failure: Mutex::new(None),
        }
    }

    fn finish_error(&self, error: anyhow::Error) -> anyhow::Error {
        if self.awaiting_startup_receipt.load(Ordering::Relaxed) {
            crate::transport::mark_outcome_unknown(error)
        } else {
            error
        }
    }
}

struct Supervisor {
    stop: watch::Sender<bool>,
    thread: Option<thread::JoinHandle<()>>,
    cancellation: CancellationToken,
    status: Arc<TransportStatus>,
}
impl Supervisor {
    fn await_welcome(
        &mut self,
        ready: sync::Receiver<Welcome>,
        deadline: Duration,
    ) -> Result<Welcome> {
        let wait_error = match ready.recv_timeout(deadline) {
            Ok(welcome) => return Ok(welcome),
            Err(error) => error,
        };
        // Join before sampling: Hello may have entered the mux while this
        // caller was timing out, and teardown may have preserved a receipt.
        self.cancel_and_join();
        let failure = self.status.failure.lock().unwrap().take();
        let error = match (wait_error, failure) {
            (sync::RecvTimeoutError::Timeout, Some(error)) => {
                error.context("waiting for remote session handshake deadline")
            }
            (_, Some(error)) => error,
            (wait_error, None) => {
                anyhow::Error::new(wait_error).context("waiting for remote session handshake")
            }
        };
        Err(self.status.finish_error(error))
    }

    fn cancel(&self) {
        self.cancellation.cancel();
    }
    fn retire(&self) {
        self.stop.send_replace(true);
    }
    fn cancel_and_join(&mut self) {
        self.cancel();
        self.join();
    }
    fn join(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
    fn stop(&mut self) {
        self.retire();
        self.join();
    }
}
impl Drop for Supervisor {
    fn drop(&mut self) {
        // Explicit native retirement drains accepted mutation receipts on the
        // transport thread. Stale admission/force cancellation closes promptly.
        // Neither path joins child/bridge teardown from the terminal thread.
        if !*self.stop.borrow() {
            self.cancel();
        }
    }
}

/// Owns the SSH child and sole native lifetime. Endpoint clones cannot keep an
/// attachment alive and cannot reconnect after this object is disconnected.
pub struct RemoteSession {
    client: RegisteredClient,
    supervisor: Supervisor,
}
impl RemoteSession {
    /// Establish, register and activate one existing attachment; failures are never replayed.
    pub fn connect(target: RemoteTarget) -> Result<Self> {
        let detach_others = target.detach_others;
        let mut session = Self::register(target)?;
        session.activate_once(detach_others)?;
        Ok(session)
    }

    /// Headless admission. Interactive attachments use cancellable admission
    /// and activate only after coordinator identity/alias approval.
    fn register(target: RemoteTarget) -> Result<Self> {
        let (welcome, connector, mut supervisor) =
            Self::establish(target, None, CancellationToken::new())?;
        match RegisteredClient::register_connector(connector, welcome.session, welcome.agent_socket)
        {
            Ok(client) => Ok(Self { client, supervisor }),
            Err(error) => {
                supervisor.cancel_and_join();
                Err(error)
            }
        }
    }

    /// Establish and register on an admission worker. Only the initial TUI
    /// attempt supplies bootstrap geometry; the token owns this SSH transport
    /// through activation and cancels all relays, including blocked reads.
    pub(crate) fn register_cancellable(
        target: RemoteTarget,
        open_session: Option<Size>,
        cancellation: CancellationToken,
    ) -> Result<(Self, SpawnDefaults)> {
        let (welcome, connector, mut supervisor) =
            Self::establish(target, open_session, cancellation.clone())?;
        let admission: Result<_> = (|| {
            ensure!(!cancellation.is_cancelled(), "remote admission cancelled");
            let client = RegisteredClient::register_connector(
                connector,
                welcome.session,
                welcome.agent_socket,
            )?;
            let defaults = spawn_defaults(client.endpoint(), client.session())?;
            ensure!(!cancellation.is_cancelled(), "remote admission cancelled");
            Ok((client, defaults))
        })();
        match admission {
            Ok((client, defaults)) => Ok((Self { client, supervisor }, defaults)),
            Err(error) => {
                // This API runs only on a connection worker. Its completion
                // must not outlive an owned SSH child on failed admission.
                supervisor.cancel_and_join();
                Err(error)
            }
        }
    }

    pub(crate) fn activate_once(&mut self, detach_others: bool) -> Result<()> {
        let result = self.client.activate_once(detach_others);
        if result.is_err() {
            self.client.cancel();
            self.supervisor.cancel_and_join();
        }
        result
    }
    pub(crate) fn activate_cancellable(
        &mut self,
        detach_others: bool,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        let result = self
            .client
            .activate_cancellable(detach_others, cancellation);
        if result.is_err() {
            self.client.cancel();
            self.supervisor.cancel_and_join();
        }
        result
    }

    /// Discover one existing remote session without registering or activating a
    /// native client, changing takeover state, or publishing an agent source.
    pub fn inspect(target: RemoteTarget) -> Result<SessionInfo> {
        ensure!(
            !target.detach_others,
            "remote inspection cannot detach other clients"
        );
        ensure!(
            !target.forward_agent,
            "remote inspection cannot forward an SSH agent"
        );
        let (welcome, _connector, mut supervisor) =
            Self::establish(target, None, CancellationToken::new())?;
        supervisor.stop();
        Ok(welcome.session)
    }

    fn establish(
        target: RemoteTarget,
        open_session: Option<Size>,
        cancellation: CancellationToken,
    ) -> Result<(Welcome, Arc<RemoteConnector>, Supervisor)> {
        ensure!(!cancellation.is_cancelled(), "remote admission cancelled");
        let command = ssh_command(&target, open_session)?;
        let mode = if open_session.is_some() {
            HandshakeMode::Bootstrap
        } else {
            HandshakeMode::Existing
        };
        Self::establish_command(target, cancellation, command, mode)
    }

    fn establish_command(
        target: RemoteTarget,
        cancellation: CancellationToken,
        command: Command,
        mode: HandshakeMode,
    ) -> Result<(Welcome, Arc<RemoteConnector>, Supervisor)> {
        // Parent cancellation retires this attempt, but transport cleanup must
        // never cancel its caller's generation token. Otherwise a real error
        // completion is mistaken for a stale attempt and silently discarded.
        let cancellation = cancellation.child_token();
        let mut nonce = [0; 32];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut nonce)?;
        let hello = Hello {
            session_name: target.session_name,
            native_family: PROTOCOL_VERSION,
            required_capabilities: wire::SUPPORTED_CAPABILITIES,
            connection_nonce: nonce,
            forward_agent: target.forward_agent,
        };
        let (sender, receiver) = mpsc::channel(STREAMS - 1);
        let connector = Arc::new(RemoteConnector {
            sender,
            lifetime: Arc::new(Semaphore::new(1)),
            control: Arc::new(Semaphore::new(15)),
            observations: Arc::new(Semaphore::new(77)),
            bulk: Arc::new(Semaphore::new(2)),
            displays: Arc::new(Semaphore::new(4)),
        });
        let (stop, stop_rx) = watch::channel(false);
        let (ready, ready_rx) = sync::sync_channel(1);
        let status = Arc::new(TransportStatus::new(mode));
        let transport_status = status.clone();
        let transport_cancellation = cancellation.clone();
        let thread = thread::Builder::new()
            .name("bkpr-remote-ssh".into())
            .spawn(move || {
                // Keep the channel open until a failed attempt has reaped SSH,
                // drained stderr and published its original typed error.
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .context("creating remote transport runtime")
                    .and_then(|runtime| {
                        runtime.block_on(run_ssh(
                            command,
                            hello,
                            receiver,
                            stop_rx,
                            ready.clone(),
                            transport_cancellation,
                            &transport_status,
                        ))
                    });
                if let Err(error) = result {
                    *transport_status.failure.lock().unwrap() = Some(error);
                }
            })?;
        let mut supervisor = Supervisor {
            stop,
            thread: Some(thread),
            cancellation,
            status,
        };
        let welcome = supervisor.await_welcome(ready_rx, mode.caller_timeout())?;
        Ok((welcome, connector, supervisor))
    }
    /// Authoritative session identity captured during registration.
    pub fn info(&self) -> &SessionInfo {
        self.client.session()
    }
    /// Native registration identity only; never exposes the capability token.
    pub fn client_id(&self) -> &str {
        self.client.client_id()
    }
    /// Clone request access sharing this attachment's revocable authority.
    pub fn endpoint(&self) -> Endpoint {
        self.client.endpoint().clone()
    }
    /// Lifecycle consumption never waits for SSH teardown. Explicit native
    /// detach events take precedence over a coincident transport failure.
    pub fn poll_lifecycle(&mut self) -> Result<Lifecycle> {
        self.poll_lifecycle_with_stop(false)
    }

    /// Retire lifetime authority without aborting an admitted session-stop receipt.
    pub(crate) fn poll_stopping_lifecycle(&mut self) -> Result<Lifecycle> {
        self.poll_lifecycle_with_stop(true)
    }

    fn poll_lifecycle_with_stop(&mut self, stopping: bool) -> Result<Lifecycle> {
        let result = self.client.poll_lifecycle();
        if !matches!(result, Ok(Lifecycle::Active)) {
            if stopping || matches!(result, Ok(Lifecycle::Detached { .. })) {
                self.supervisor.retire();
            } else {
                self.supervisor.cancel();
            }
            if matches!(result, Ok(Lifecycle::TransportClosed))
                && let Some(error) = self.supervisor.status.failure.lock().unwrap().as_ref()
            {
                bail!("remote transport disconnected: {error:#}");
            }
        }
        result
    }

    pub(crate) fn take_role_events(
        &mut self,
    ) -> crate::transport::client_lifetime::RoleInvalidation {
        self.client.take_role_events()
    }
    /// Close this attachment's authority/SSH without joining or detaching any
    /// other native client. No daemon or application process is terminated.
    pub fn cancel(&mut self) {
        self.client.cancel();
        self.supervisor.cancel();
    }
    /// Intentional nonblocking detach: stop new authority immediately, but keep
    /// accepted mutation streams alive until their original receipts drain.
    pub fn retire(&mut self) {
        self.client.cancel();
        self.supervisor.retire();
    }
    /// Detach the native client and join SSH teardown; call outside the input loop.
    pub fn disconnect(&mut self) -> Result<()> {
        let result = self.client.detach();
        self.supervisor.stop();
        result
    }
    /// Pollable lifetime descriptor, or `None` after local retirement.
    pub fn lifetime_fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        self.client.lifetime_fd()
    }

    pub(crate) fn close_for_shutdown(&mut self) {
        self.client.close_for_shutdown();
        self.supervisor.retire();
    }
}

#[derive(serde::Deserialize)]
struct DefaultsReply {
    session: SessionInfo,
    #[serde(default)]
    spawn_defaults: Option<SpawnDefaults>,
}

pub(crate) fn spawn_defaults(endpoint: &Endpoint, expected: &SessionInfo) -> Result<SpawnDefaults> {
    use std::os::unix::ffi::OsStrExt;
    let reply: DefaultsReply =
        serde_json::from_value(endpoint.checked(bkpr_protocol::Operation::SessionInfo)?)
            .context("reading authoritative remote spawn defaults before activation")?;
    ensure!(
        reply.session == *expected,
        "remote session or daemon changed while reading spawn defaults"
    );
    let defaults = reply.spawn_defaults.context(
        "remote daemon does not provide authoritative spawn defaults; a compatible remote bkprd is required",
    )?;
    ensure!(
        !defaults.argv.is_empty()
            && !defaults.argv[0].is_empty()
            && defaults.argv.iter().all(|arg| !arg.contains('\0'))
            && defaults.cwd.is_absolute()
            && defaults.home.is_absolute()
            && !defaults.cwd.as_os_str().as_bytes().contains(&0)
            && !defaults.home.as_os_str().as_bytes().contains(&0),
        "remote daemon returned invalid spawn defaults"
    );
    Ok(defaults)
}

fn helper_command(target: &RemoteTarget, open_session: Option<Size>) -> Result<String> {
    let executable = target
        .helper
        .as_deref()
        .unwrap_or_else(|| std::path::Path::new("bkpr"));
    let executable = executable
        .to_str()
        .context("remote helper executable must be UTF-8")?;
    ensure!(
        !executable.is_empty() && !executable.chars().any(char::is_control),
        "invalid remote helper executable"
    );
    const INVOCATION: &str = "' __remote-helper --stdio";
    const OPEN_SESSION: &str = " --open-session";
    // Four spaces and decimal fields for two u16s and two u32s.
    let extra = open_session.map_or(0, |_| OPEN_SESSION.len() + 34);
    let mut command = String::with_capacity(executable.len() + 1 + INVOCATION.len() + extra);
    command.push('\'');
    let mut quoted = executable.split('\'');
    command.push_str(quoted.next().unwrap_or_default());
    for piece in quoted {
        command.push_str("'\\''");
        command.push_str(piece);
    }
    command.push_str(INVOCATION);
    if let Some(Size {
        cols,
        rows,
        cell_width,
        cell_height,
    }) = open_session
    {
        write!(
            command,
            "{OPEN_SESSION} {cols} {rows} {cell_width} {cell_height}"
        )
        .expect("writing to a String");
    }
    Ok(command)
}
fn ssh_command(target: &RemoteTarget, open_session: Option<Size>) -> Result<Command> {
    ensure!(
        !target.destination.is_empty()
            && !target.destination.starts_with('-')
            && !target
                .destination
                .chars()
                .any(|c| c.is_control() || c.is_whitespace()),
        "invalid SSH destination"
    );
    bkpr_protocol::valid_session_name(&target.session_name)?;
    let helper = helper_command(target, open_session)?;
    let mut command = Command::new("ssh");
    // Launch authority and pane snapshots belong to the local process tree.
    // A user's SendEnv configuration must not carry them to another machine.
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"BKPR_") {
            command.env_remove(name);
        }
    }
    if let Some(config) = &target.ssh_config {
        command.arg("-F").arg(config);
    }
    command.args([
        "-T",
        "-x",
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "RequestTTY=no",
        "-o",
        "ControlMaster=no",
        "-o",
        "ControlPath=none",
        "-o",
        "ControlPersist=no",
        "-o",
        "UpdateHostKeys=no",
    ]);
    if target.forward_agent {
        command.arg("-A");
    } else {
        command.args(["-o", "ForwardAgent=no"]);
    }
    command.arg("--").arg(&target.destination).arg(helper);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    Ok(command)
}

fn mux_config() -> yamux::Config {
    let mut config = yamux::Config::default();
    // Set streams first: yamux checks receive_window >= streams * 256 KiB.
    config
        .set_max_num_streams(STREAMS)
        .set_max_connection_receive_window(Some(RECEIVE_WINDOW))
        .set_split_send_size(CHUNK)
        .set_read_after_close(false);
    config
}

struct Duplex<R, W> {
    read: R,
    write: W,
}
impl<R: tokio::io::AsyncRead + Unpin, W: Unpin> tokio::io::AsyncRead for Duplex<R, W> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().read).poll_read(cx, buf)
    }
}
impl<R: Unpin, W: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for Duplex<R, W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().write).poll_write(cx, bytes)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().write).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().write).poll_shutdown(cx)
    }
}

type MuxOpen = oneshot::Sender<Result<yamux::Stream>>;
async fn drive_mux<T: AsyncRead + AsyncWrite + Unpin>(
    mut connection: yamux::Connection<T>,
    mut opens: mpsc::Receiver<MuxOpen>,
    inbound: mpsc::Sender<yamux::Stream>,
) -> Result<()> {
    let mut pending: Option<MuxOpen> = None;
    loop {
        enum Event {
            Inbound(Option<yamux::Result<yamux::Stream>>),
            Outbound(yamux::Result<yamux::Stream>),
            Abandoned,
        }
        tokio::select! {
            open = opens.recv(), if pending.is_none() => { pending = open; }
            event = poll_fn(|cx| {
                if let Poll::Ready(stream) = connection.poll_next_inbound(cx) { return Poll::Ready(Event::Inbound(stream)); }
                if let Some(reply) = pending.as_mut() {
                    if reply.poll_closed(cx).is_ready() {
                        return Poll::Ready(Event::Abandoned);
                    }
                    if let Poll::Ready(stream) = connection.poll_new_outbound(cx) {
                        return Poll::Ready(Event::Outbound(stream));
                    }
                }
                Poll::Pending
            }) => match event {
                Event::Inbound(Some(Ok(stream))) => inbound.try_send(stream).map_err(|_| anyhow::anyhow!("remote peer exceeded inbound admission bound"))?,
                Event::Inbound(Some(Err(error))) => return Err(error.into()),
                Event::Inbound(None) => bail!("remote multiplexed connection reached EOF"),
                Event::Outbound(result) => { if let Some(reply) = pending.take() { let _ = reply.send(result.map_err(Into::into)); } }
                Event::Abandoned => { pending = None; }
            }
        }
    }
}
async fn open_mux(opens: &mpsc::Sender<MuxOpen>) -> Result<yamux::Stream> {
    let (reply, rx) = oneshot::channel();
    opens
        .send(reply)
        .await
        .context("remote multiplexer stopped")?;
    rx.await
        .context("remote multiplexer stopped opening stream")?
}
async fn read_control(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> Result<Control> {
    read_control_inner(stream, false).await
}

async fn read_control_inner(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
    awaiting_welcome: bool,
) -> Result<Control> {
    let mut header = [0; remote_wire::HEADER_LEN];
    let start = if awaiting_welcome {
        let received = stream
            .read(&mut header)
            .await
            .context("reading remote control header")?;
        if received == 0 {
            return Err(anyhow::Error::new(std::io::Error::from(
                std::io::ErrorKind::UnexpectedEof,
            ))
            .context("reading remote control header")
            .context(NoWelcome));
        }
        received
    } else {
        0
    };
    stream
        .read_exact(&mut header[start..])
        .await
        .context("reading remote control header")?;
    let length = remote_wire::frame_payload_len(&header)?;
    let mut bytes = vec![0; length];
    stream
        .read_exact(&mut bytes)
        .await
        .context("reading remote control payload")?;
    remote_wire::decode(&bytes)
}

fn control_frame(control: &Control) -> Result<Vec<u8>> {
    let mut codec = remote_wire::Codec::new();
    remote_wire::encode_frame(codec.encode(control)?)
}

async fn write_control(
    stream: &mut (impl tokio::io::AsyncWrite + Unpin),
    control: &Control,
) -> Result<()> {
    stream.write_all(&control_frame(control)?).await?;
    stream.flush().await?;
    Ok(())
}

/// The unreaped group leader pins its numeric process-group identity. Descendant
/// proxy/jump processes inherit that group; daemon/application processes run on
/// the remote host and are never members of this local transport group.
struct OwnedSsh {
    child: tokio::process::Child,
}
impl OwnedSsh {
    fn terminate(&mut self) {
        use rustix::process::{Pid, Signal, kill_process_group};
        if let Some(pid) = self.child.id() {
            // Signal before wait: reaping first would permit PID/PGID reuse.
            // process_group(0) made this child, not the client, the group leader.
            if let Some(leader) = Pid::from_raw(pid as i32) {
                let _ = kill_process_group(leader, Signal::KILL);
            }
            let _ = self.child.start_kill();
        }
    }
}
impl Drop for OwnedSsh {
    fn drop(&mut self) {
        self.terminate();
    }
}

async fn run_ssh(
    mut command: Command,
    hello: Hello,
    receiver: mpsc::Receiver<OpenPair>,
    stop: watch::Receiver<bool>,
    ready: sync::SyncSender<Welcome>,
    cancellation: CancellationToken,
    status: &TransportStatus,
) -> Result<()> {
    ensure!(!cancellation.is_cancelled(), "remote admission cancelled");
    let mut owned = OwnedSsh {
        child: command
            .process_group(0)
            .spawn()
            .context("launching system OpenSSH")?,
    };
    let io = Duplex {
        read: owned.child.stdout.take().unwrap(),
        write: owned.child.stdin.take().unwrap(),
    };
    let mut stderr = owned.child.stderr.take().unwrap();
    let diagnostics = Arc::new(Mutex::new((true, VecDeque::with_capacity(STDERR_LIMIT))));
    let diagnostics_task = diagnostics.clone();
    let mut stderr_task = tokio::spawn(async move {
        let mut buffer = [0; 4096];
        while let Ok(count) = stderr.read(&mut buffer).await {
            if count == 0 {
                break;
            }
            let (starts_at_line, ring) = &mut *diagnostics_task.lock().unwrap();
            for byte in &buffer[..count] {
                if ring.len() == STDERR_LIMIT {
                    *starts_at_line = ring.pop_front() == Some(b'\n');
                }
                ring.push_back(*byte);
            }
        }
    });
    let client_family = hello.native_family;
    let result = tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(anyhow::anyhow!("owned SSH transport cancelled")),
        result = client_transport(io, hello, receiver, stop, ready, status) => result,
    };
    owned.terminate();
    let _ = owned.child.wait().await;
    // Process exit doesn't establish that its stderr pipe has been drained.
    // An inherited writer must not keep attachment cleanup waiting forever.
    if timeout(Duration::from_millis(250), &mut stderr_task)
        .await
        .is_err()
    {
        stderr_task.abort();
        let _ = stderr_task.await;
    }
    result.map_err(|error| {
        let (starts_at_line, ring) = &mut *diagnostics.lock().unwrap();
        ssh_diagnostic(
            error,
            status.mode,
            client_family,
            *starts_at_line,
            ring.make_contiguous(),
        )
    })
}

fn ssh_diagnostic(
    error: anyhow::Error,
    mode: HandshakeMode,
    client_family: u32,
    starts_at_line: bool,
    stderr: &[u8],
) -> anyhow::Error {
    let text = String::from_utf8_lossy(stderr);
    let mut lines = text.split_inclusive('\n');
    if !starts_at_line {
        lines.next();
    }
    let mut reasons = lines.filter_map(|line| {
        line.strip_suffix('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line))
            .and_then(|line| line.strip_prefix("Error: "))
    });
    // Legacy stderr isn't bound to the Hello and can't acknowledge a bootstrap.
    let legacy =
        error.is::<NoWelcome>() && reasons.clone().any(|line| line == LEGACY_FAMILY_REFUSAL);
    let missing = mode == HandshakeMode::Existing
        && error.is::<HandshakeInterrupted>()
        && reasons.any(|line| line == ABSENT_SESSION_REASON);
    let text: String = text
        .chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                '\u{fffd}'
            } else {
                c
            }
        })
        .collect();
    let error = error.context(format!("owned SSH transport ended; bounded stderr: {text}"));
    if legacy {
        error.context(RemoteIncompatibleBuild::LegacyHint { client_family })
    } else if missing {
        error.context(RemoteSessionMissing)
    } else {
        error
    }
}

fn classify_handshake_io(error: anyhow::Error) -> anyhow::Error {
    use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset, UnexpectedEof};
    if error.downcast_ref::<std::io::Error>().is_some_and(|cause| {
        matches!(
            cause.kind(),
            BrokenPipe | ConnectionAborted | ConnectionReset | UnexpectedEof
        )
    }) {
        error.context(HandshakeInterrupted)
    } else {
        error
    }
}

async fn client_transport<R, W>(
    io: Duplex<R, W>,
    hello: Hello,
    mut receiver: mpsc::Receiver<OpenPair>,
    mut stop: watch::Receiver<bool>,
    ready: sync::SyncSender<Welcome>,
    status: &TransportStatus,
) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (opens, open_rx) = mpsc::channel(STREAMS);
    let (incoming, mut incoming_rx) = mpsc::channel(1);
    let mut workers = JoinSet::new();
    let mut bridges = JoinSet::new();
    workers.spawn(drive_mux(
        yamux::Connection::new(io.compat(), mux_config(), yamux::Mode::Client),
        open_rx,
        incoming,
    ));
    let handshake = async {
        let mut control = open_mux(&opens)
            .await
            .context(HandshakeInterrupted)?
            .compat();
        let frame = control_frame(&Control::Hello(hello.clone()))?;
        let written = if status.mode == HandshakeMode::Bootstrap {
            let written = control
                .write(&frame)
                .await
                .map_err(|error| classify_handshake_io(error.into()))?;
            ensure!(written != 0, "writing remote Hello returned zero bytes");
            status
                .awaiting_startup_receipt
                .store(true, Ordering::Relaxed);
            written
        } else {
            0
        };
        control
            .write_all(&frame[written..])
            .await
            .map_err(|error| classify_handshake_io(error.into()))?;
        control
            .flush()
            .await
            .map_err(|error| classify_handshake_io(error.into()))?;
        let welcome = match read_control_inner(&mut control, true)
            .await
            .map_err(classify_handshake_io)?
        {
            Control::Welcome(welcome) => welcome,
            Control::Failure(error) => {
                let incompatible_native_family = error.incompatible_native_family;
                ensure!(
                    incompatible_native_family
                        .is_none_or(|family| family.get() != hello.native_family),
                    "invalid remote family refusal: helper named the client's own native family {}",
                    hello.native_family
                );
                status
                    .awaiting_startup_receipt
                    .store(false, Ordering::Relaxed);
                let missing = error.message == ABSENT_SESSION_REASON;
                let error = anyhow::anyhow!("remote helper rejected connection: {}", error.message);
                if let Some(helper_family) = incompatible_native_family {
                    return Err(error.context(RemoteIncompatibleBuild::Refused {
                        client_family: hello.native_family,
                        helper_family,
                    }));
                }
                return Err(if missing {
                    error.context(RemoteSessionMissing)
                } else {
                    error
                });
            }
            _ => bail!("remote helper omitted Welcome"),
        };
        welcome.validate_for(&hello)?;
        status
            .awaiting_startup_receipt
            .store(false, Ordering::Relaxed);
        Ok::<_, anyhow::Error>((control, welcome))
    };
    let (control, welcome) = tokio::select! {
        result = timeout(status.mode.timeout(), handshake) => result.context("remote handshake deadline")??,
        _ = stop.changed() => bail!("remote connection abandoned during handshake"),
    };
    let heartbeat = Duration::from_millis(welcome.heartbeat_interval_ms.into());
    let lease = Duration::from_millis(welcome.lease_timeout_ms.into());
    ready
        .send(welcome)
        .map_err(|_| anyhow::anyhow!("remote caller abandoned connection"))?;
    workers.spawn(client_lease(control, heartbeat, lease));
    loop {
        tokio::select! {
            _ = stop.changed() => {
                // RegisteredClient already revoked new operations and closed its
                // lifetime/observations. Keep the mux and heartbeat alive while
                // accepted mutations deliver their original replies; never retry.
                receiver.close();
                while let Ok(pair) = receiver.try_recv() { let _ = pair.reply.send(Err(anyhow::anyhow!("remote attachment disconnected before dispatch"))); }
                timeout(DRAIN_TIMEOUT, async { while bridges.join_next().await.is_some() {} })
                    .await.context("remote accepted-mutation drain deadline; remaining outcomes unknown")?;
                return Ok(());
            }
            _ = bridges.join_next(), if !bridges.is_empty() => {}
            incoming = incoming_rx.recv() => { drop(incoming); bail!("remote helper opened an unsolicited stream"); }
            worker = workers.join_next() => {
                match worker { Some(Ok(Ok(()))) => bail!("remote transport worker unexpectedly ended"), Some(Ok(Err(error))) => return Err(error), Some(Err(error)) => return Err(error.into()), None => bail!("remote transport workers stopped") }
            }
            pair = receiver.recv(), if bridges.len() < STREAMS - 1 => {
                let Some(mut pair) = pair else { return Ok(()); };
                let stream = tokio::select! {
                    biased;
                    _ = pair.reply.closed() => continue,
                    result = timeout(OPEN_TIMEOUT, open_mux(&opens)) => match result {
                        Ok(Ok(stream)) => stream,
                        Ok(Err(error)) => { let _ = pair.reply.send(Err(error)); continue; }
                        Err(error) => { let _ = pair.reply.send(Err(error.into())); continue; }
                    },
                };
                let OpenPair { stream: local, permit, reply } = pair;
                local.set_nonblocking(true)?;
                let local = tokio::net::UnixStream::from_std(local)?;
                if reply.send(Ok(())).is_err() { continue; }
                // Per-request failures remain native EOF/errors, not a whole-transport failure.
                bridges.spawn(async move { let _permit = permit; let _ = bridge(local, stream, false).await; });
            }
        }
    }
}

/// Cancel the other direction on EOF. Native clients do not half-close requests:
/// client-side EOF means cancellation; daemon-side EOF follows the final reply.
/// Calling close only on the response direction sends FIN after queued bytes.
/// Dropping an open yamux stream instead sends RST (yamux on_drop_stream).
async fn bridge(local: tokio::net::UnixStream, remote: yamux::Stream, helper: bool) -> Result<()> {
    let (mut local_read, mut local_write) = local.into_split();
    let (mut remote_read, mut remote_write) = tokio::io::split(remote.compat());
    let local_to_remote = async {
        copy_chunks(&mut local_read, &mut remote_write).await?;
        if helper {
            remote_write.shutdown().await?;
        }
        Ok::<_, std::io::Error>(())
    };
    let remote_to_local = async {
        copy_chunks(&mut remote_read, &mut local_write).await?;
        if !helper {
            local_write.shutdown().await?;
        }
        Ok::<_, std::io::Error>(())
    };
    tokio::select! { result = local_to_remote => result?, result = remote_to_local => result? }
    Ok(())
}
async fn copy_chunks<R: tokio::io::AsyncRead + Unpin, W: tokio::io::AsyncWrite + Unpin>(
    read: &mut R,
    write: &mut W,
) -> std::io::Result<()> {
    let mut bytes = [0; CHUNK];
    loop {
        let count = read.read(&mut bytes).await?;
        if count == 0 {
            return Ok(());
        }
        write.write_all(&bytes[..count]).await?;
        // yamux's bounded per-stream command queue and 16 KiB split size bound
        // outbound storage; yield even when all writes are immediately ready.
        tokio::task::yield_now().await;
    }
}

/// Run only in the dedicated helper process. All native UDS connections therefore
/// have the same authenticated kernel peer PID; no local authority is synthesized.
/// Resolve one validated Hello on a blocking worker. The resolver must honor
/// cancellation on transport loss; already dispatched changes are not undone.
pub fn serve_helper(
    resolver: impl FnOnce(&Hello, &CancellationToken) -> Result<ResolvedSession> + Send + 'static,
) -> Result<()> {
    use std::io::IsTerminal;
    ensure!(
        !std::io::stdin().is_terminal() && !std::io::stdout().is_terminal(),
        "remote helper requires piped binary stdin and stdout"
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        use std::os::fd::AsFd;
        let io = Duplex {
            read: Pipe::new(std::io::stdin().as_fd().try_clone_to_owned()?.into())?,
            write: Pipe::new(std::io::stdout().as_fd().try_clone_to_owned()?.into())?,
        };
        helper_transport(io, resolver).await
    })
}

async fn helper_transport(
    io: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    resolver: impl FnOnce(&Hello, &CancellationToken) -> Result<ResolvedSession> + Send + 'static,
) -> Result<()> {
    let (opens, open_rx) = mpsc::channel(STREAMS);
    let (incoming, mut incoming_rx) = mpsc::channel(STREAMS);
    let mut workers = JoinSet::new();
    let mut bridges = JoinSet::new();
    workers.spawn(drive_mux(
        yamux::Connection::new(io.compat(), mux_config(), yamux::Mode::Server),
        open_rx,
        incoming,
    ));
    let _opens = opens; // No outbound native streams; keep driver channel live.
    let mut control = timeout(HANDSHAKE_TIMEOUT, incoming_rx.recv())
        .await
        .context("remote Hello stream deadline")?
        .context("remote transport closed before Hello")?
        .compat();
    let hello = match timeout(HANDSHAKE_TIMEOUT, read_control(&mut control))
        .await
        .context("remote Hello deadline")?
    {
        Ok(Control::Hello(hello)) => hello,
        Ok(_) => bail!("first remote control must be Hello"),
        Err(error) => {
            if let Some(&mismatch) = error.downcast_ref::<remote_wire::NativeFamilyMismatch>() {
                write_refusal(&mut control, remote_wire::Failure::incompatible(mismatch)).await;
            }
            return Err(error);
        }
    };
    let (hello, resolved) = {
        let cancellation = CancellationToken::new();
        let worker_token = cancellation.clone();
        let _cancel_on_exit = cancellation.drop_guard();
        let resolving = tokio::task::spawn_blocking(move || {
            let result = resolver(&hello, &worker_token);
            (hello, result)
        });
        tokio::select! {
            biased;
            worker = workers.join_next() => {
                worker.context("remote multiplexer stopped during session resolution")??
                    .context("remote transport failed during session resolution")?;
                bail!("remote multiplexer stopped during session resolution");
            }
            early_control = control.read_u8() => {
                early_control.context("remote control stream closed during session resolution")?;
                bail!("remote control sent before Welcome");
            }
            result = resolving => result.context("remote session resolver worker failed")?,
        }
    };
    let resolved = match resolved {
        Ok(resolved) => resolved,
        // Failure is a known receipt. An ambiguous native open must instead
        // end the transport without one; the client already tracks dispatch.
        Err(error) if crate::transport::outcome_unknown(&error) => return Err(error),
        Err(error) => {
            write_refusal(
                &mut control,
                remote_wire::Failure::new(format!("{error:#}")),
            )
            .await;
            return Err(error);
        }
    };
    let welcome = Welcome {
        session: resolved.info,
        connection_nonce: hello.connection_nonce,
        capabilities: wire::SUPPORTED_CAPABILITIES,
        agent_socket: if hello.forward_agent {
            resolved.agent_socket
        } else {
            None
        },
        heartbeat_interval_ms: HEARTBEAT_MS,
        lease_timeout_ms: LEASE_MS,
    };
    welcome.validate_for(&hello)?;
    timeout(
        OPEN_TIMEOUT,
        write_control(&mut control, &Control::Welcome(welcome)),
    )
    .await
    .context("remote Welcome deadline")??;
    workers.spawn(helper_lease(
        control,
        Duration::from_millis(LEASE_MS.into()),
    ));
    let permits = Arc::new(Semaphore::new(STREAMS - 1));
    loop {
        tokio::select! {
            _ = bridges.join_next(), if !bridges.is_empty() => {}
            worker = workers.join_next() => match worker {
                Some(Ok(Err(error))) => return Err(error), Some(Err(error)) => return Err(error.into()),
                Some(Ok(Ok(()))) => return Ok(()), None => return Ok(()),
            },
            stream = incoming_rx.recv(), if bridges.len() < STREAMS - 1 => {
                let stream = stream.context("remote transport closed")?;
                let permit = permits.clone().try_acquire_owned().context("remote native stream limit exceeded")?;
                let socket = resolved.socket.clone();
                bridges.spawn(async move {
                    let _permit = permit;
                    if let Ok(Ok(local)) = timeout(OPEN_TIMEOUT, tokio::net::UnixStream::connect(socket)).await
                        && socket_bounds(&local).is_ok()
                    {
                        let _ = bridge(local, stream, true).await;
                    }
                });
            }
        }
    }
}

async fn write_refusal(
    control: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
    failure: remote_wire::Failure,
) {
    let _ = timeout(OPEN_TIMEOUT, async {
        write_control(control, &Control::Failure(failure)).await?;
        // Yamux flush queues bytes; keep the driver alive until the peer closes.
        let _ = control.read_u8().await;
        Ok::<_, anyhow::Error>(())
    })
    .await;
}

fn socket_bounds(socket: &impl std::os::fd::AsRawFd) -> Result<()> {
    let size: libc::c_int = (2 * CHUNK) as libc::c_int;
    for option in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
        // SAFETY: valid owned socket descriptor, correctly sized integer pointer.
        let result = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                option,
                (&size as *const libc::c_int).cast(),
                std::mem::size_of_val(&size) as libc::socklen_t,
            )
        };
        ensure!(
            result == 0,
            "setting remote stream socket buffer: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}

/// Tokio stdin uses a non-cancellable blocking thread. The helper instead owns
/// nonblocking pipe descriptors so parent EOF/deadline can always terminate it.
struct Pipe(tokio::io::unix::AsyncFd<std::fs::File>);
impl Pipe {
    fn new(file: std::fs::File) -> Result<Self> {
        use std::os::fd::AsRawFd;
        // SAFETY: fcntl acts on the valid owned descriptor; no pointers involved.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        ensure!(
            flags >= 0,
            "reading helper pipe flags: {}",
            std::io::Error::last_os_error()
        );
        let result =
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };
        ensure!(
            result == 0,
            "setting helper pipe nonblocking: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: File owns this descriptor. Pipe never exposes, replaces or
        // closes it before AsyncFd deregisters and drops the owned file.
        Ok(Self(unsafe { tokio::io::unix::AsyncFd::register(file)? }))
    }
}
impl tokio::io::AsyncRead for Pipe {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        loop {
            let mut ready = std::task::ready!(self.0.poll_read_ready(cx))?;
            match ready.try_io(|inner| {
                let mut file = inner.get_ref();
                file.read(buf.initialize_unfilled())
            }) {
                Ok(Ok(count)) => {
                    buf.advance(count);
                    return Poll::Ready(Ok(()));
                }
                Ok(Err(error)) => return Poll::Ready(Err(error)),
                Err(_) => continue,
            }
        }
    }
}
impl tokio::io::AsyncWrite for Pipe {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        use std::io::Write;
        loop {
            let mut ready = std::task::ready!(self.0.poll_write_ready(cx))?;
            match ready.try_io(|inner| {
                let mut file = inner.get_ref();
                file.write(bytes)
            }) {
                Ok(result) => return Poll::Ready(result),
                Err(_) => continue,
            }
        }
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

async fn client_lease(
    control: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    heartbeat: Duration,
    lease: Duration,
) -> Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    async fn send(
        write: &mut (impl tokio::io::AsyncWrite + Unpin),
        sent: &AtomicU64,
        heartbeat: Duration,
        lease: Duration,
    ) -> Result<()> {
        let mut timer = tokio::time::interval(heartbeat);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut sequence = 0u64;
        loop {
            timer.tick().await;
            sequence = sequence
                .checked_add(1)
                .context("remote heartbeat sequence exhausted")?;
            sent.store(sequence, Ordering::Release);
            timeout(lease, write_control(write, &Control::Ping { sequence }))
                .await
                .context("remote heartbeat write deadline")??;
        }
    }
    async fn receive(
        read: &mut (impl tokio::io::AsyncRead + Unpin),
        sent: &AtomicU64,
        lease: Duration,
    ) -> Result<()> {
        let mut expected = 1u64;
        loop {
            match timeout(lease, read_control(read))
                .await
                .context("remote helper receive lease expired")??
            {
                Control::Pong { sequence }
                    if sequence == expected && sequence <= sent.load(Ordering::Acquire) =>
                {
                    expected = expected
                        .checked_add(1)
                        .context("remote heartbeat sequence exhausted")?;
                }
                _ => bail!("remote helper sent invalid heartbeat control"),
            }
        }
    }
    let (mut read, mut write) = tokio::io::split(control);
    let sent = AtomicU64::new(0);
    tokio::try_join!(
        send(&mut write, &sent, heartbeat, lease),
        receive(&mut read, &sent, lease)
    )?;
    Ok(())
}

async fn helper_lease(
    mut control: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    lease: Duration,
) -> Result<()> {
    let mut previous = 0u64;
    loop {
        match timeout(lease, read_control(&mut control))
            .await
            .context("remote parent receive lease expired")??
        {
            Control::Ping { sequence }
                if sequence
                    == previous
                        .checked_add(1)
                        .context("heartbeat sequence exhausted")? =>
            {
                previous = sequence;
                timeout(
                    lease,
                    write_control(&mut control, &Control::Pong { sequence }),
                )
                .await
                .context("remote heartbeat write deadline")??;
            }
            Control::Close => return Ok(()),
            _ => bail!("invalid remote parent control"),
        }
    }
}

#[cfg(test)]
#[path = "remote_tests.rs"]
mod tests;

#[cfg(test)]
mod handshake_tests {
    use super::*;

    fn target() -> RemoteTarget {
        RemoteTarget {
            destination: "fixture".into(),
            session_name: "existing".into(),
            helper: None,
            ssh_config: None,
            forward_agent: false,
            detach_others: false,
        }
    }

    fn start_handshake(
        mode: HandshakeMode,
        family: u32,
    ) -> (Supervisor, sync::Receiver<Welcome>, tokio::io::DuplexStream) {
        let (client_io, server_io) = tokio::io::duplex(CHUNK * 2);
        let (read, write) = tokio::io::split(client_io);
        let (sender, receiver) = mpsc::channel(1);
        let (stop, stop_rx) = watch::channel(false);
        let (ready, ready_rx) = sync::sync_channel(1);
        let status = Arc::new(TransportStatus::new(mode));
        let transport_status = status.clone();
        let cancellation = CancellationToken::new();
        let transport_cancellation = cancellation.clone();
        let thread = thread::spawn(move || {
            let _sender = sender;
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    tokio::select! {
                        biased;
                        _ = transport_cancellation.cancelled() => bail!("transport cancelled"),
                        result = client_transport(
                            Duplex { read, write },
                            Hello {
                                session_name: "existing".into(),
                                native_family: family,
                                required_capabilities: wire::SUPPORTED_CAPABILITIES,
                                connection_nonce: [7; 32],
                                forward_agent: false,
                            },
                            receiver, stop_rx, ready.clone(), &transport_status,
                        ) => result,
                    }
                });
            *transport_status.failure.lock().unwrap() = result.err();
        });
        (
            Supervisor {
                stop,
                thread: Some(thread),
                cancellation,
                status,
            },
            ready_rx,
            server_io,
        )
    }

    #[test]
    fn existing_only_does_not_inherit_bootstrap_budget() {
        let existing = HandshakeMode::Existing;
        let bootstrap = HandshakeMode::Bootstrap;
        assert!(existing.timeout() < existing.caller_timeout());
        assert!(existing.caller_timeout() < bootstrap.timeout());
        assert!(bootstrap.timeout() < bootstrap.caller_timeout());
    }

    #[test]
    fn ssh_helper_disables_x11_even_with_agent_forwarding() {
        let mut target = target();
        target.forward_agent = true;
        let command = ssh_command(&target, None).unwrap();
        let mut options = command.as_std().get_args().take_while(|arg| *arg != "--");
        assert!(options.any(|arg| arg == "-x"));
    }

    #[test]
    fn hello_encoding_failure_is_known_even_with_bootstrap_permission() {
        let (mut client, ready, _io) =
            start_handshake(HandshakeMode::Bootstrap, PROTOCOL_VERSION.wrapping_add(1));
        let error = client.await_welcome(ready, OPEN_TIMEOUT).unwrap_err();
        assert!(format!("{error:#}").contains("unsupported remote native wire family"));
        assert!(!crate::transport::outcome_unknown(&error));
    }

    #[tokio::test]
    async fn only_a_valid_framed_family_refusal_resolves_startup_uncertainty() {
        for valid in [true, false] {
            let family = NonZeroU32::new(PROTOCOL_VERSION + u32::from(valid)).unwrap();
            let error = receive_family_refusal(family, valid).await;
            if valid {
                assert!(matches!(
                    error.downcast_ref::<RemoteIncompatibleBuild>(),
                    Some(RemoteIncompatibleBuild::Refused { client_family, helper_family })
                    if *client_family == PROTOCOL_VERSION && *helper_family == family
                ));
            } else {
                assert!(!error.is::<RemoteIncompatibleBuild>());
                assert!(!error.is::<RemoteSessionMissing>());
                assert!(format!("{error:#}").contains("invalid remote family refusal"));
            }
            assert_eq!(crate::transport::outcome_unknown(&error), !valid);
        }
    }

    async fn receive_family_refusal(family: NonZeroU32, valid: bool) -> anyhow::Error {
        let (mut client, ready, io) = start_handshake(HandshakeMode::Bootstrap, PROTOCOL_VERSION);
        let (opens, open_rx) = mpsc::channel(1);
        let (incoming, mut incoming_rx) = mpsc::channel(1);
        let mux = tokio::spawn(drive_mux(
            yamux::Connection::new(io.compat(), mux_config(), yamux::Mode::Server),
            open_rx,
            incoming,
        ));
        let mut control = timeout(OPEN_TIMEOUT, incoming_rx.recv())
            .await
            .unwrap()
            .unwrap()
            .compat();
        let Control::Hello(hello) = read_control(&mut control).await.unwrap() else {
            panic!("expected client Hello")
        };
        let refusal = if valid {
            remote_wire::Failure::incompatible(remote_wire::NativeFamilyMismatch {
                client_family: hello.native_family,
                helper_family: family,
            })
        } else {
            remote_wire::Failure {
                message: ABSENT_SESSION_REASON.into(),
                incompatible_native_family: Some(family),
            }
        };
        write_control(&mut control, &Control::Failure(refusal))
            .await
            .unwrap();
        let error = tokio::task::spawn_blocking(move || client.await_welcome(ready, OPEN_TIMEOUT))
            .await
            .unwrap()
            .unwrap_err();
        drop(opens);
        mux.abort();
        error
    }

    #[tokio::test]
    async fn helper_failure_requires_the_exact_absent_session_reason() {
        for (reason, missing) in [
            (ABSENT_SESSION_REASON, true),
            (
                "checking a path: session runtime directory is absent",
                false,
            ),
        ] {
            let (mut client, ready, server_io) =
                start_handshake(HandshakeMode::Bootstrap, PROTOCOL_VERSION);
            let helper = tokio::spawn(helper_transport(server_io, move |_, _| {
                Err(anyhow::anyhow!(reason))
            }));
            let error =
                tokio::task::spawn_blocking(move || client.await_welcome(ready, OPEN_TIMEOUT))
                    .await
                    .unwrap()
                    .unwrap_err();
            assert_eq!(error.is::<RemoteSessionMissing>(), missing);
            assert!(format!("{error:#}").contains(reason));
            assert!(!crate::transport::outcome_unknown(&error));
            helper.await.unwrap().unwrap_err();
        }
    }

    #[tokio::test]
    async fn ambiguous_native_open_does_not_send_a_known_failure_receipt() {
        let (mut client, ready, io) = start_handshake(HandshakeMode::Bootstrap, PROTOCOL_VERSION);
        let helper = tokio::spawn(helper_transport(io, |_, _| {
            Err(crate::transport::mark_outcome_unknown(anyhow::anyhow!(
                "lost native receipt"
            )))
        }));
        let error = tokio::task::spawn_blocking(move || client.await_welcome(ready, OPEN_TIMEOUT))
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.is::<HandshakeInterrupted>());
        assert!(!error.is::<RemoteIncompatibleBuild>());
        assert!(crate::transport::outcome_unknown(&error));
        assert!(crate::transport::outcome_unknown(
            &helper.await.unwrap().unwrap_err()
        ));
    }

    #[test]
    fn legacy_stderr_can_hint_at_incompatibility_but_cannot_resolve_a_lost_receipt() {
        let status = TransportStatus::new(HandshakeMode::Bootstrap);
        status
            .awaiting_startup_receipt
            .store(true, Ordering::Relaxed);
        let complete = format!("Error: {LEGACY_FAMILY_REFUSAL}\n");
        for (stderr, starts_at_line, hint) in [
            (complete.as_bytes(), true, true),
            (complete.as_bytes(), false, false),
            (complete.trim_end().as_bytes(), true, false),
            (b"".as_slice(), true, false),
        ] {
            let error = ssh_diagnostic(
                anyhow::anyhow!("transport ended").context(NoWelcome),
                status.mode,
                PROTOCOL_VERSION,
                starts_at_line,
                stderr,
            );
            let error = status.finish_error(error);
            assert_eq!(error.is::<RemoteIncompatibleBuild>(), hint);
            assert!(crate::transport::outcome_unknown(&error));
        }
    }

    #[tokio::test]
    async fn outer_wait_timeout_is_unknown_only_for_a_dispatched_bootstrap() {
        for mode in [HandshakeMode::Existing, HandshakeMode::Bootstrap] {
            let (mut client, ready, io) = start_handshake(mode, PROTOCOL_VERSION);
            let (started, resolver_started) = oneshot::channel();
            let helper = tokio::spawn(helper_transport(io, move |_, cancellation| {
                started.send(()).unwrap();
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(cancellation.cancelled());
                bail!("helper resolution cancelled");
            }));
            timeout(OPEN_TIMEOUT, resolver_started)
                .await
                .unwrap()
                .unwrap();
            let error = client.await_welcome(ready, Duration::ZERO).unwrap_err();
            assert!(format!("{error:#}").contains("remote session handshake deadline"));
            assert_eq!(
                crate::transport::outcome_unknown(&error),
                mode == HandshakeMode::Bootstrap
            );
            timeout(OPEN_TIMEOUT, helper)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
        }
    }

    #[test]
    fn early_ssh_eof_classifies_exact_legacy_stderr_after_cleanup() {
        for (line, missing) in [
            ("Error: session runtime directory is absent", true),
            ("warning: Error: session runtime directory is absent", false),
        ] {
            let mut command = Command::new("/bin/sh");
            command
                .args([
                    "-c",
                    "printf '%10000s\\n%s\\n' '' \"$1\" >&2",
                    "fake-ssh",
                    line,
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            let cancellation = CancellationToken::new();
            let error = RemoteSession::establish_command(
                target(),
                cancellation.clone(),
                command,
                HandshakeMode::Existing,
            )
            .err()
            .expect("SSH closed without a Welcome");
            assert_eq!(error.is::<RemoteSessionMissing>(), missing);
            assert!(error.is::<HandshakeInterrupted>());
            assert!(format!("{error:#}").contains(line));
            assert!(!cancellation.is_cancelled());
        }
    }
}
