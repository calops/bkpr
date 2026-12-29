use super::{
    checked_payload_response, checked_response, request_client_stream, request_stream_using,
    validate_response,
};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::roles::{RoleEventKind, RoleRequest};
use bkpr_protocol::{
    ClientAuthority, Operation, PaneSnapshot, Payload, Request, SessionInfo, scene_wire,
    wire::{self, Codec, Kind},
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    ffi::OsString,
    io::Read,
    net::Shutdown,
    os::{
        fd::{AsFd, BorrowedFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Duration,
};

#[path = "display_access.rs"]
mod display_access;
pub use display_access::DisplayStream;

const MAX_LIFETIME_PAYLOAD: usize = 64 * 1024;

const LIFECYCLE_READ_BUDGET: usize = 16 * 1024;

#[derive(Debug)]
struct DetachedBeforeDispatch;
impl std::fmt::Display for DetachedBeforeDispatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("client attachment detached; request not dispatched")
    }
}
impl std::error::Error for DetachedBeforeDispatch {}

/// Only local revocation before dispatch qualifies. In-flight cancellation
/// remains an unknown outcome and must never be reported as undispatched.
pub fn detached_before_dispatch(error: &anyhow::Error) -> bool {
    error.is::<DetachedBeforeDispatch>() && !super::outcome_unknown(error)
}

#[derive(Debug)]
pub(crate) struct NativeRetirement {
    reason: String,
}
impl std::fmt::Display for NativeRetirement {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "client attachment retired: {}", self.reason)
    }
}
impl std::error::Error for NativeRetirement {}

struct LeaseState {
    revoked: bool,
    session_ended: bool,
    next_request: u64,
    requests: HashMap<u64, ActiveRequest>,
}

struct ActiveRequest {
    stream: UnixStream,
    observational: bool,
}

fn observational(operation: &Operation) -> bool {
    if let Operation::Channels { request } = operation {
        return request.is_observational();
    }
    matches!(
        operation,
        Operation::Inspect
            | Operation::SessionInfo
            | Operation::Wait { .. }
            | Operation::RecoveryList
            | Operation::Usage { .. }
            | Operation::Notifications {
                request: bkpr_protocol::NotificationRequest::Health {}
                    | bkpr_protocol::NotificationRequest::Inspect { .. }
                    | bkpr_protocol::NotificationRequest::Subscribe { .. }
                    | bkpr_protocol::NotificationRequest::PolicyGet {},
            }
            | Operation::Pane {
                request: bkpr_protocol::PaneRequest::Inspect
                    | bkpr_protocol::PaneRequest::Poll { .. },
                ..
            }
            | Operation::Roles {
                request: RoleRequest::Snapshot {},
            }
            | Operation::Display {
                request: bkpr_protocol::display::DisplayRequest {
                    action: bkpr_protocol::display::DisplayAction::Inspect {},
                    ..
                },
            }
    )
}

struct Lease {
    authority: Option<ClientAuthority>,
    session_id: Option<String>,
    cancellation: tokio_util::sync::CancellationToken,
    supports_wheel_notch: AtomicBool,
    state: Mutex<LeaseState>,
}

impl Lease {
    fn revoke(&self) {
        let mut state = self.state.lock().unwrap();
        state.revoked = true;
        self.cancellation.cancel();
        // Observations are cancellable; accepted mutations must drain their
        // actual reply rather than manufacturing an unknown outcome.
        for request in state
            .requests
            .values()
            .filter(|request| request.observational)
        {
            let _ = request.stream.shutdown(Shutdown::Both);
        }
    }
}
/// Admission classes let remote observations exhaust only their own capacity.
#[derive(Clone, Copy)]
pub(crate) enum ConnectionPurpose {
    Lifetime,
    Control,
    Observation,
    Bulk,
    Display { rebaseline: bool },
}

/// Opens worker-owned streams without retaining attachment lifetime ownership.
pub(crate) trait Connector: Send + Sync {
    fn connect(&self, purpose: ConnectionPurpose) -> Result<UnixStream>;
    fn connect_cancellable(
        &self,
        purpose: ConnectionPurpose,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> Result<UnixStream> {
        ensure!(!cancellation.is_cancelled(), "native connection cancelled");
        self.connect(purpose)
    }
    /// Open without blocking the executor; dropping the future cancels admission.
    fn connect_async<'a>(
        &'a self,
        purpose: ConnectionPurpose,
        cancellation: &'a tokio_util::sync::CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<UnixStream>> + Send + 'a>>;
    fn remote(&self) -> bool {
        false
    }
}

/// Offline UI state has neither an address nor an administrative backend.
struct UnavailableConnector;
impl Connector for UnavailableConnector {
    fn connect(&self, _purpose: ConnectionPurpose) -> Result<UnixStream> {
        Err(DetachedBeforeDispatch.into())
    }
    fn connect_async<'a>(
        &'a self,
        _purpose: ConnectionPurpose,
        _cancellation: &'a tokio_util::sync::CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<UnixStream>> + Send + 'a>> {
        Box::pin(async { Err(DetachedBeforeDispatch.into()) })
    }
}

struct LocalConnector(PathBuf);
impl Connector for LocalConnector {
    fn connect(&self, _purpose: ConnectionPurpose) -> Result<UnixStream> {
        UnixStream::connect(&self.0).with_context(|| format!("connecting to {}", self.0.display()))
    }
    fn connect_cancellable(
        &self,
        purpose: ConnectionPurpose,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> Result<UnixStream> {
        let stream = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(self.connect_async(purpose, cancellation))?;
        stream.set_nonblocking(false)?;
        Ok(stream)
    }
    fn connect_async<'a>(
        &'a self,
        _purpose: ConnectionPurpose,
        cancellation: &'a tokio_util::sync::CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<UnixStream>> + Send + 'a>> {
        Box::pin(async move {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!("local connection cancelled"),
                stream = tokio::net::UnixStream::connect(&self.0) => {
                    stream
                        .with_context(|| format!("connecting to {}", self.0.display()))?
                        .into_std()
                        .context("converting local native stream")
                }
            }
        })
    }
}

/// Immutable destination and launch-local authority. Clones share revocation;
/// they do not keep the dedicated attachment lifetime connection alive.
#[derive(Clone)]
pub struct Endpoint {
    connector: Arc<dyn Connector>,
    lease: Arc<Lease>,
    graphical_panes: bool,
    chat_panes: bool,
}

impl Endpoint {
    fn new(socket: &Path, authority: Option<ClientAuthority>) -> Self {
        Self::from_connector(Arc::new(LocalConnector(socket.to_owned())), authority, None)
    }

    fn from_connector(
        connector: Arc<dyn Connector>,
        authority: Option<ClientAuthority>,
        session_id: Option<String>,
    ) -> Self {
        Self {
            connector,
            lease: Arc::new(Lease {
                authority,
                session_id,
                cancellation: tokio_util::sync::CancellationToken::new(),
                supports_wheel_notch: AtomicBool::new(false),
                state: Mutex::new(LeaseState {
                    revoked: false,
                    session_ended: false,
                    next_request: 0,
                    requests: HashMap::new(),
                }),
            }),
            graphical_panes: false,
            chat_panes: false,
        }
    }

    pub(crate) fn with_graphical_panes(mut self) -> Self {
        self.graphical_panes = true;
        self
    }

    /// Receive chat panes and their layout leaves in replies. Without this,
    /// the daemon omits them.
    pub fn with_chat_panes(mut self) -> Self {
        self.chat_panes = true;
        self
    }

    fn codec(&self) -> wire::Codec {
        let mut codec = wire::Codec::new();
        if self.graphical_panes {
            codec = codec.with_graphical_panes();
        }
        if self.chat_panes {
            codec = codec.with_chat_panes();
        }
        codec
    }

    /// Explicit no-backend state for an unattached UI. Every clone is revoked
    /// before publication and can never dispatch a native request.
    pub fn unavailable() -> Self {
        let endpoint = Self::from_connector(Arc::new(UnavailableConnector), None, None);
        endpoint.lease.revoke();
        endpoint
    }

    /// Explicitly unbound headless/admin access, never inferred client access.
    /// The server rejects this endpoint's use of managed-client-owned views.
    pub fn admin(socket: &Path) -> Self {
        Self::new(socket, None)
    }

    #[cfg(test)]
    pub(crate) fn unmanaged(socket: &Path) -> Self {
        Self::admin(socket)
    }

    #[cfg(test)]
    pub(crate) fn registered_fixture(socket: &Path, session: &str) -> Self {
        Self::from_connector(
            Arc::new(LocalConnector(socket.to_owned())),
            Some(ClientAuthority {
                client_id: "fixture-client".into(),
                token: "fixture-token".into(),
            }),
            Some(session.into()),
        )
    }

    /// Local authoritative lifecycle state, shared by every endpoint clone.
    /// This does not turn an earlier unrelated request failure into cancellation.
    pub fn is_revoked(&self) -> bool {
        self.lease.state.lock().unwrap().revoked
    }

    /// Wait without polling until this attachment's shared authority is revoked.
    pub(crate) async fn wait_revoked(&self) {
        self.lease.cancellation.cancelled().await;
    }

    pub(crate) fn session_ended(&self) -> bool {
        self.lease.state.lock().unwrap().session_ended
    }

    pub(crate) fn is_remote(&self) -> bool {
        self.connector.remote()
    }

    pub(crate) fn attachment_session(&self) -> Option<&str> {
        self.lease.session_id.as_deref()
    }

    pub(crate) fn file_cancellation(&self) -> &tokio_util::sync::CancellationToken {
        &self.lease.cancellation
    }

    pub(crate) fn with_file_stream<T>(
        &self,
        request: bkpr_protocol::channels::ChannelRequest,
        cancel: &crate::channel_files::TransferCancellation<'_>,
        runtime: &tokio::runtime::Runtime,
        run: impl FnOnce(crate::channel_files::FileStream<'_>, Payload) -> Result<T>,
    ) -> Result<T> {
        self.ensure_live()?;
        let authority = self
            .lease
            .authority
            .as_ref()
            .context("file transfer requires registration")?;
        let purpose = if matches!(
            request,
            bkpr_protocol::channels::ChannelRequest::BeginFile { .. }
                | bkpr_protocol::channels::ChannelRequest::ReadFile { .. }
        ) {
            ConnectionPurpose::Bulk
        } else {
            ConnectionPurpose::Control
        };
        let stream = runtime.block_on(async {
            let user_cancel = cancel.user();
            tokio::select! {
                biased;
                _ = self.wait_revoked() => Err(DetachedBeforeDispatch.into()),
                stream = self.connector.connect_async(purpose, user_cancel) => stream,
            }
        })?;
        self.ensure_live()?;
        // FileStream watches the lease until FIN, then drains an upload receipt.
        // Tracking it as an ordinary observation would close that receipt socket.
        crate::channel_files::with_cancel(stream, cancel, runtime, |mut stream| {
            let op = Operation::Channels { request };
            let payload = super::file_admission(stream.socket(), Some(authority), op)?;
            run(stream, payload)
        })
    }

    /// Reject locally revoked authority before dispatching a request.
    pub fn ensure_live(&self) -> Result<()> {
        if self.is_revoked() {
            return Err(DetachedBeforeDispatch.into());
        }
        Ok(())
    }

    /// Dispatch exactly once; never replay a request after disconnect/takeover.
    pub fn checked(&self, operation: Operation) -> Result<Value> {
        self.checked_payload(operation)?.into_json()
    }

    /// Worker-only admission observations. Cancellation closes this request,
    /// while the attachment's lease remains the authority for every clone.
    pub fn checked_cancellable(
        &self,
        operation: Operation,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> Result<Value> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(self.checked_observation_async(operation, cancellation))
    }

    /// Observe once on the caller's runtime, cancelling connect/read on either
    /// request cancellation or attachment revocation. Never replay an error.
    pub(crate) async fn checked_observation_async(
        &self,
        operation: Operation,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> Result<Value> {
        self.checked_observation_payload_async(operation, cancellation)
            .await?
            .into_json()
    }

    pub(crate) async fn checked_observation_payload_async(
        &self,
        operation: Operation,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> Result<Payload> {
        ensure!(
            observational(&operation),
            "cancellable endpoint request must be observational"
        );
        self.ensure_live()?;
        let dispatched = std::cell::Cell::new(false);
        let result = tokio::select! {
            biased;
            _ = self.lease.cancellation.cancelled() => {
                Err(if dispatched.get() {
                    super::mark_outcome_unknown(
                        std::io::Error::new(
                            std::io::ErrorKind::NotConnected,
                            "client attachment detached",
                        )
                        .into(),
                    )
                } else {
                    DetachedBeforeDispatch.into()
                })
            },
            _ = cancellation.cancelled() => {
                let error = anyhow::anyhow!("client observation cancelled");
                Err(if dispatched.get() { super::mark_outcome_unknown(error) } else { error })
            },
            response = async {
                let stream = self
                    .connector
                    .connect_async(ConnectionPurpose::Observation, cancellation)
                    .await?;
                let _inflight = self.track_request(&stream, true)?;
                stream.set_nonblocking(true)?;
                let mut stream = tokio::net::UnixStream::from_std(stream)?;
                self.ensure_live()?;
                dispatched.set(true);
                let response = match &self.lease.authority {
                    Some(authority) => super::request_client_async(
                        &mut stream, authority, &operation, self.codec(),
                    ).await,
                    None => super::request_async(
                        &mut stream, &Request::new(operation), self.codec(), wire::MAX_RESPONSE,
                    ).await,
                }?;
                checked_payload_response(response)
            } => response,
        };
        result.map_err(super::observation_error)
    }

    fn track_request(&self, stream: &UnixStream, observational: bool) -> Result<Inflight<&Lease>> {
        Inflight::new(self.lease.as_ref(), stream, observational)
    }

    /// Stop the captured session runtime once, retaining recovery intent.
    ///
    /// Runs on a worker. A lost receipt leaves the outcome unknown; never replay it.
    pub(crate) fn stop_session(&self, session: &SessionInfo) -> Result<()> {
        use bkpr_protocol::administration as admin;

        self.ensure_live()?;
        ensure!(
            self.lease.authority.is_some(),
            "session stop requires a registered attachment"
        );
        let request = admin::Request::Stop {
            expected: admin::Identity::Session {
                daemon_id: session.daemon_id.clone(),
                session_id: session.session_id.clone(),
                session_instance_id: session.session_instance_id.clone(),
            },
        };
        let mut stream = self.connector.connect(ConnectionPurpose::Control)?;
        stream.set_read_timeout(Some(Duration::from_secs(15)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let _inflight = self.track_request(&stream, false)?;
        admin::write_request(&mut stream, &request).map_err(|error| {
            if error.is::<std::io::Error>() {
                super::mark_outcome_unknown(error)
            } else {
                error
            }
        })?;
        match admin::read_response(&mut stream).map_err(super::mark_outcome_unknown)? {
            admin::Response::Stopped {} => Ok(()),
            admin::Response::Rejected { error } => bail!("session stop failed: {error}"),
            admin::Response::Identified { .. } => Err(super::mark_outcome_unknown(
                anyhow::anyhow!("session stop returned an identity instead of its outcome"),
            )),
        }
    }

    /// Dispatch without converting binary pane scenes into diagnostic JSON.
    pub fn checked_payload(&self, operation: Operation) -> Result<Payload> {
        self.checked_payload_if(operation, || true)?
            .context("unconditional native request was not dispatched")
    }

    pub(crate) fn checked_payload_if(
        &self,
        operation: Operation,
        admit: impl FnOnce() -> bool,
    ) -> Result<Option<Payload>> {
        let is_observation = observational(&operation);
        let result = (|| -> Result<Option<Payload>> {
            ensure!(
                !matches!(
                    &operation,
                    Operation::Client { .. } | Operation::ClientRegister { .. }
                ),
                "client authority cannot be nested or registered through an endpoint"
            );
            ensure!(
                !self.connector.remote()
                    || !matches!(
                        &operation,
                        Operation::HarnessBegin { .. }
                            | Operation::HarnessEvent { .. }
                            | Operation::HarnessContext { .. }
                            | Operation::Agent { .. }
                    ),
                "remote managed endpoint cannot carry native harness or agent authority"
            );
            self.ensure_live()?;
            let purpose = if is_observation {
                ConnectionPurpose::Observation
            } else {
                ConnectionPurpose::Control
            };
            let mut stream = self.connector.connect(purpose)?;
            stream.set_read_timeout(Some(Duration::from_secs(15)))?;
            stream.set_write_timeout(Some(Duration::from_secs(5)))?;
            let _inflight = self.track_request(&stream, is_observation)?;
            let response = match &self.lease.authority {
                Some(authority) => {
                    request_client_stream(&mut stream, authority, &operation, self.codec(), admit)?
                }
                None if admit() => Some(request_stream_using(
                    &mut stream,
                    &Request::new(operation),
                    self.codec(),
                )?),
                None => None,
            };
            response.map(checked_payload_response).transpose()
        })();
        if is_observation {
            result.map_err(super::observation_error)
        } else {
            result
        }
    }

    /// Decode owned scene bytes directly, before the poller advances its cursors.
    pub fn checked_scene(
        &self,
        operation: Operation,
    ) -> Result<(PaneSnapshot, Option<scene_wire::DecodedScene>)> {
        let Payload::Pane(payload) = self.checked_payload(operation)? else {
            bail!("pane response omitted native scene payload");
        };
        let metadata: PaneSnapshot =
            serde_json::from_value(payload.metadata).context("decoding pane snapshot metadata")?;
        ensure!(
            metadata.frame.is_none(),
            "native pane metadata must not contain a JSON frame"
        );
        let scene = payload
            .scene
            .as_deref()
            .map(scene_wire::decode)
            .transpose()
            .context("decoding native pane scene")?;
        if let Some(scene) = &scene {
            ensure!(
                scene.revision == metadata.revision,
                "native pane scene revision does not match snapshot metadata"
            );
        }
        Ok((metadata, scene))
    }
}

struct Inflight<L: std::borrow::Borrow<Lease>> {
    lease: L,
    id: u64,
}

impl<L: std::borrow::Borrow<Lease>> Inflight<L> {
    fn new(lease: L, stream: &UnixStream, observational: bool) -> Result<Self> {
        let cancellation = stream.try_clone()?;
        let id = {
            let mut state = lease.borrow().state.lock().unwrap();
            if state.revoked {
                return Err(DetachedBeforeDispatch.into());
            }
            let id = state.next_request;
            state.next_request = state.next_request.wrapping_add(1);
            state.requests.insert(
                id,
                ActiveRequest {
                    stream: cancellation,
                    observational,
                },
            );
            id
        };
        Ok(Self { lease, id })
    }
}

impl<L: std::borrow::Borrow<Lease>> Drop for Inflight<L> {
    fn drop(&mut self) {
        self.lease
            .borrow()
            .state
            .lock()
            .unwrap()
            .requests
            .remove(&self.id);
    }
}

#[derive(Deserialize)]
struct SessionReply {
    session: SessionInfo,
}
#[derive(Deserialize)]
struct RegistrationReply {
    client: ClientAuthority,
    session: SessionInfo,
}

fn capture_agent_socket(value: Option<OsString>) -> Result<Option<PathBuf>> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let path = PathBuf::from(value);
    Ok(Some(if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .context("reading client invocation directory for SSH agent source")?
            .join(path)
    }))
}

/// Native detach reasons distinguish explicit user/session retirement from
/// lifetime transport cleanup. Only the coordinator owns reconnect policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lifecycle {
    /// No retirement or transport closure has been observed.
    Active,
    /// Explicit retirement, including unrecognized reasons. Preserve the fact
    /// without inferring user intent; policy must not automatically retry it.
    Detached {
        /// Exact backend retirement reason.
        reason: String,
    },
    /// The lifetime stream ended without explicit user/session retirement.
    TransportClosed,
}

/// Coalesced role observations from this attachment's lifetime stream.
#[derive(Default)]
pub(crate) struct RoleInvalidation {
    /// Refresh the live roster projection.
    pub(crate) roster: bool,
    /// Highest pending approval revision, if any.
    pub(crate) approvals: Option<u64>,
}

/// Owns the sole lifetime stream. Dropping this object revokes every endpoint
/// clone and closes the stream, even when workers still retain endpoints.
pub struct RegisteredClient {
    endpoint: Endpoint,
    session: SessionInfo,
    lifetime: Option<UnixStream>,
    lifecycle: Lifecycle,
    pending: Vec<u8>,
    role_events: RoleInvalidation,
    activation_attempted: bool,
    agent_socket: Option<PathBuf>,
}

impl RegisteredClient {
    /// Register a local attachment without activating takeover or attaching views.
    ///
    /// Captures the current SSH agent socket for this registration only.
    pub fn register(socket: &Path) -> Result<Self> {
        let agent_socket = capture_agent_socket(std::env::var_os("SSH_AUTH_SOCK"))?;
        Self::register_with_agent_socket(socket, agent_socket)
    }

    /// Cancellation covers local UDS connection, identity discovery and native
    /// registration. No activation or mutation is retried.
    pub fn register_cancellable(
        socket: &Path,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> Result<Self> {
        let agent_socket = capture_agent_socket(std::env::var_os("SSH_AUTH_SOCK"))?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("creating cancellable local registration runtime")?
            .block_on(async {
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => bail!("local attachment registration cancelled"),
                    registered = async {
                        let mut probe = tokio::net::UnixStream::connect(socket).await
                            .with_context(|| format!("connecting to {}", socket.display()))?;
                        let response = super::request_async(
                            &mut probe,
                            &Request::new(Operation::SessionInfo),
                            wire::Codec::new(),
                            wire::MAX_RESPONSE,
                        ).await?;
                        let expected: SessionReply = serde_json::from_value(checked_response(response)?)
                            .context("decoding server session identity")?;
                        Self::validate_identity(&expected.session)?;
                        let mut lifetime = tokio::net::UnixStream::connect(socket).await?;
                        let response = super::request_async(
                            &mut lifetime,
                            &Request::new(Operation::ClientRegister {
                                session_id: expected.session.session_id.clone(),
                                daemon_id: expected.session.daemon_id.clone(),
                                session_instance_id: expected.session.session_instance_id.clone(),
                            }),
                            wire::Codec::new(),
                            MAX_LIFETIME_PAYLOAD,
                        ).await?;
                        Self::from_registration(
                            Arc::new(LocalConnector(socket.to_owned())),
                            expected.session, agent_socket, lifetime.into_std()?, response,
                        )
                    } => registered,
                }
            })
    }

    fn register_with_agent_socket(socket: &Path, agent_socket: Option<PathBuf>) -> Result<Self> {
        let session: SessionReply =
            serde_json::from_value(super::checked(socket, Operation::SessionInfo)?)
                .context("decoding server session identity")?;
        Self::register_connector(
            Arc::new(LocalConnector(socket.to_owned())),
            session.session,
            agent_socket,
        )
    }

    /// Register against an already-validated identity. In particular remote
    /// registration must never probe/rebase to a replacement daemon.
    pub(crate) fn register_connector(
        connector: Arc<dyn Connector>,
        expected: SessionInfo,
        agent_socket: Option<PathBuf>,
    ) -> Result<Self> {
        Self::validate_identity(&expected)?;
        let mut lifetime = connector.connect(ConnectionPurpose::Lifetime)?;
        lifetime.set_read_timeout(Some(Duration::from_secs(15)))?;
        lifetime.set_write_timeout(Some(Duration::from_secs(5)))?;
        let request = Request::new(Operation::ClientRegister {
            session_id: expected.session_id.clone(),
            daemon_id: expected.daemon_id.clone(),
            session_instance_id: expected.session_instance_id.clone(),
        });
        let mut codec = Codec::new();
        wire::write_frame(
            &mut lifetime,
            Kind::Request,
            codec.encode_request(&request)?,
        )?;
        // Read exactly the ACK: a coalesced takeover event must remain on the
        // socket so the frontend's lifecycle descriptor is still readable.
        let bytes = wire::read_frame(&mut lifetime, Kind::Response, MAX_LIFETIME_PAYLOAD)?;
        let response =
            wire::decode_response_owned(bytes).context("decoding client registration response")?;
        Self::from_registration(connector, expected, agent_socket, lifetime, response)
    }

    fn validate_identity(session: &SessionInfo) -> Result<()> {
        bkpr_protocol::valid_session_name(&session.name)?;
        ensure!(
            !session.session_id.is_empty()
                && !session.daemon_id.is_empty()
                && !session.session_instance_id.is_empty(),
            "server omitted session, daemon or session instance identity"
        );
        Ok(())
    }

    fn from_registration(
        connector: Arc<dyn Connector>,
        expected: SessionInfo,
        agent_socket: Option<PathBuf>,
        lifetime: UnixStream,
        response: bkpr_protocol::Response,
    ) -> Result<Self> {
        let registered: RegistrationReply =
            serde_json::from_value(checked_response(validate_response(response)?)?)
                .context("decoding registered client identity")?;
        ensure!(
            registered.session == expected,
            "server session runtime changed during registration"
        );
        ensure!(
            !registered.client.client_id.is_empty() && !registered.client.token.is_empty(),
            "server omitted client authority"
        );
        lifetime.set_read_timeout(None)?;
        lifetime.set_write_timeout(None)?;
        lifetime.set_nonblocking(true)?;
        Ok(Self {
            endpoint: Endpoint::from_connector(
                connector,
                Some(registered.client),
                Some(expected.session_id),
            ),
            session: registered.session,
            lifetime: Some(lifetime),
            lifecycle: Lifecycle::Active,
            pending: Vec::new(),
            role_events: RoleInvalidation::default(),
            activation_attempted: false,
            agent_socket,
        })
    }

    /// Shared request authority, revoked when this registration retires.
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }
    /// Authoritative session identity returned by registration.
    pub fn session(&self) -> &SessionInfo {
        &self.session
    }
    /// Authoritative session identity returned by registration.
    pub fn info(&self) -> &SessionInfo {
        &self.session
    }
    pub(crate) fn client_id(&self) -> &str {
        &self
            .endpoint
            .lease
            .authority
            .as_ref()
            .expect("registered client retains its native authority")
            .client_id
    }
    /// Pollable lifetime descriptor, or `None` after local retirement.
    pub fn lifetime_fd(&self) -> Option<BorrowedFd<'_>> {
        self.lifetime.as_ref().map(AsFd::as_fd)
    }

    fn ensure_activation_live(&mut self) -> Result<()> {
        match self.poll_lifecycle()? {
            Lifecycle::Active => Ok(()),
            Lifecycle::Detached { reason } => Err(NativeRetirement { reason }.into()),
            Lifecycle::TransportClosed => bail!("client transport closed before activation"),
        }
    }

    /// Must be called only after frontend initialization, before attaching views.
    /// Even an ambiguous failure consumes the attempt: takeover is never replayed.
    pub fn activate_once(&mut self, detach_others: bool) -> Result<()> {
        ensure!(
            !self.activation_attempted,
            "client activation already attempted; do not replay"
        );
        self.activation_attempted = true;
        self.ensure_activation_live()?;
        let value = self.endpoint.checked(Operation::ClientActivate {
            detach_others,
            agent_socket: self.agent_socket.take(),
            widgets: false,
        })?;
        Self::validate_activation(value)
    }

    /// Worker-only activation with cancellation across the native reply wait.
    /// Cancellation after dispatch is an unknown outcome, never replayable.
    pub fn activate_cancellable(
        &mut self,
        detach_others: bool,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        ensure!(
            !self.activation_attempted,
            "client activation already attempted; do not replay"
        );
        self.activation_attempted = true;
        self.ensure_activation_live()?;
        self.endpoint.ensure_live()?;
        let stream = self
            .endpoint
            .connector
            .connect_cancellable(ConnectionPurpose::Control, cancellation)?;
        stream.set_nonblocking(true)?;
        let authority = self
            .endpoint
            .lease
            .authority
            .as_ref()
            .expect("registered client retains its native authority");
        let operation = Operation::ClientActivate {
            detach_others,
            agent_socket: self.agent_socket.take(),
            widgets: false,
        };
        let value = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let mut stream = tokio::net::UnixStream::from_std(stream)?;
                let dispatched = std::cell::Cell::new(false);
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {
                        let error = anyhow::anyhow!("client activation cancelled");
                        Err(if dispatched.get() { super::mark_outcome_unknown(error) } else { error })
                    },
                    response = async {
                        dispatched.set(true);
                        super::request_client_async(&mut stream, authority, &operation, self.endpoint.codec()).await
                    } => checked_response(response?),
                }
            })?;
        Self::validate_activation(value)
    }

    fn validate_activation(value: Value) -> Result<()> {
        ensure!(
            value.get("activated").and_then(Value::as_bool) == Some(true)
                && value
                    .get("already_active")
                    .and_then(Value::as_bool)
                    .is_some(),
            "server did not confirm client activation; do not replay"
        );
        Ok(())
    }

    pub(crate) fn close_for_shutdown(&mut self) {
        self.endpoint.lease.state.lock().unwrap().session_ended = true;
        self.lifecycle = Lifecycle::Detached {
            reason: "shutdown".into(),
        };
        self.close();
    }

    /// Revoke authority and release the lifetime without a blocking detach RPC.
    /// Accepted mutations retain their original outcome; callers never replay.
    pub fn cancel(&mut self) {
        if self.lifetime.is_some() {
            self.lifecycle = Lifecycle::Detached {
                reason: "cancelled".into(),
            };
        }
        self.close();
    }

    /// Consume bounded nonblocking lifecycle input and revoke retired authority.
    pub fn poll_lifecycle(&mut self) -> Result<Lifecycle> {
        if self.lifetime.is_none() {
            return Ok(self.lifecycle.clone());
        }
        let result = self.read_lifecycle();
        if !matches!(result, Ok(Lifecycle::Active)) {
            self.lifecycle = result
                .as_ref()
                .cloned()
                .unwrap_or(Lifecycle::TransportClosed);
            self.close();
        }
        result
    }

    /// Drain the role invalidations accumulated since the previous call.
    pub(crate) fn take_role_events(&mut self) -> RoleInvalidation {
        std::mem::take(&mut self.role_events)
    }

    fn read_lifecycle(&mut self) -> Result<Lifecycle> {
        let stream = self.lifetime.as_mut().unwrap();
        let mut bytes = [0; 1024];
        let mut budget = LIFECYCLE_READ_BUDGET;
        let mut reads = LIFECYCLE_READ_BUDGET / bytes.len();
        loop {
            let target = if self.pending.len() < wire::HEADER_LEN {
                wire::HEADER_LEN
            } else {
                wire::HEADER_LEN
                    + wire::frame_payload_len(
                        &self.pending[..wire::HEADER_LEN],
                        Kind::ClientEvent,
                        MAX_LIFETIME_PAYLOAD,
                    )?
            };
            if self.pending.len() == target {
                let event = wire::decode_client_event(&self.pending[wire::HEADER_LEN..])
                    .context("decoding client lifecycle event")?;
                if let Some(role) = event.role_event().context("decoding role invalidation")? {
                    match role.kind {
                        RoleEventKind::Roster => self.role_events.roster = true,
                        RoleEventKind::Approvals => {
                            let revision = self.role_events.approvals.unwrap_or(0);
                            self.role_events.approvals = Some(revision.max(role.revision));
                        }
                    }
                    self.pending.clear();
                    continue;
                }
                ensure!(
                    event.event == "client_detached",
                    "unsupported client lifecycle event"
                );
                return match event.reason.as_str() {
                    "shutdown" => {
                        self.endpoint.lease.state.lock().unwrap().session_ended = true;
                        Ok(Lifecycle::Detached {
                            reason: event.reason,
                        })
                    }
                    "disconnected" | "owner_exited" => Ok(Lifecycle::TransportClosed),
                    _ => Ok(Lifecycle::Detached {
                        reason: event.reason,
                    }),
                };
            }
            if budget == 0 || reads == 0 {
                return Ok(Lifecycle::Active);
            }
            let length = (target - self.pending.len()).min(bytes.len()).min(budget);
            reads -= 1;
            match stream.read(&mut bytes[..length]) {
                Ok(0) => return Ok(Lifecycle::TransportClosed),
                Ok(count) => {
                    self.pending.extend_from_slice(&bytes[..count]);
                    budget -= count;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    return Ok(Lifecycle::Active);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error).context("reading client lifetime"),
            }
        }
    }

    /// Request native detach, then revoke authority even if its receipt is lost.
    pub fn detach(&mut self) -> Result<()> {
        if self.lifetime.is_none() {
            return Ok(());
        }
        let result = self.endpoint.checked(Operation::ClientDetach).map(|_| ());
        self.lifecycle = Lifecycle::Detached {
            reason: "detach".into(),
        };
        self.close();
        result
    }

    fn close(&mut self) {
        self.endpoint.lease.revoke();
        if let Some(stream) = self.lifetime.take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for RegisteredClient {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel_files::{Source, TransferClient, UploadMetadata};
    use bkpr_protocol::{ClientEvent, PROTOCOL_VERSION, Response};
    use bkpr_protocol::{bulk, channels::*};
    use std::{io::Write, os::unix::net::UnixListener, sync::mpsc, thread};
    use tokio_util::sync::CancellationToken;

    fn stop_endpoint(socket: &Path) -> Endpoint {
        Endpoint::new(
            socket,
            Some(ClientAuthority {
                client_id: "client".into(),
                token: "fixture-token".into(),
            }),
        )
    }

    fn file_endpoint(connector: impl Connector + 'static) -> Endpoint {
        Endpoint::from_connector(
            Arc::new(connector),
            Some(ClientAuthority {
                client_id: "client".into(),
                token: "fixture-token".into(),
            }),
            Some(session().session_id),
        )
    }

    fn file_request(stream: &mut UnixStream) -> ChannelRequest {
        let Operation::Client { request, .. } = read_request(stream).operation else {
            panic!("expected a registered file request");
        };
        let Operation::Channels { request } = *request else {
            panic!("expected a channel file request");
        };
        request
    }

    fn file_attachment() -> AttachmentDescriptor {
        AttachmentDescriptor {
            id: AttachmentId("fixture-attachment".into()),
            media_type: AttachmentMediaType::File,
            alt_text: None,
            byte_len: 3,
            file: Some(AttachmentFile {
                session_id: session().session_id,
                host_path: "/private/artifacts/file".into(),
                display_name: "source.txt".into(),
                mime_type: "text/plain".into(),
                sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into(),
                download_only: false,
            }),
        }
    }

    fn attachment_response(attachment: AttachmentDescriptor) -> Payload {
        Payload::Channels(ChannelResponse::AttachmentResolved { attachment })
    }

    fn upload_fixture(
        endpoint: &Endpoint,
        path: &Path,
        cancel: &CancellationToken,
        progress: impl FnMut(u64),
    ) -> Result<AttachmentDescriptor> {
        TransferClient::User(endpoint).upload(
            &ChannelId("fixture-channel".into()),
            "fixture-key",
            &mut Source::open(path)?,
            UploadMetadata {
                display_name: "source.txt",
                media_type: "text/plain",
                alt_text: None,
            },
            cancel,
            progress,
        )
    }

    #[test]
    fn upload_drains_original_receipt_after_fin_and_cancellation() {
        for retire_lease in [false, true] {
            // Durable success, definite rejection, and a lost receipt are distinct.
            for known in [Some(true), Some(false), None] {
                let directory = tempfile::tempdir().unwrap();
                let source = directory.path().join("source.txt");
                std::fs::write(&source, b"abc").unwrap();
                let socket = directory.path().join("file.sock");
                let listener = UnixListener::bind(&socket).unwrap();
                let endpoint = file_endpoint(LocalConnector(socket));
                let lease = endpoint.lease.clone();
                let cancel = CancellationToken::new();
                let server_cancel = cancel.clone();
                let server = thread::spawn(move || {
                    let (mut stream, _) = listener.accept().unwrap();
                    assert!(matches!(
                        file_request(&mut stream),
                        ChannelRequest::BeginFile { .. }
                    ));
                    stream
                        .write_all(&payload_response(bulk::Admission::Ready.into_payload()))
                        .unwrap();
                    bulk::receive(&mut stream, &mut std::io::sink(), 3).unwrap();
                    if retire_lease {
                        lease.revoke();
                    } else {
                        server_cancel.cancel();
                    }
                    if let Some(ok) = known {
                        let result = ok.then(|| attachment_response(file_attachment()));
                        stream
                            .write_all(&reply(Response {
                                version: PROTOCOL_VERSION,
                                ok,
                                result,
                                error: (!ok).then(|| "upload rejected".into()),
                                failure: None,
                            }))
                            .unwrap();
                    }
                });
                let result = upload_fixture(&endpoint, &source, &cancel, |_| {});
                server.join().unwrap();
                match known {
                    Some(true) => assert_eq!(result.unwrap().id.as_ref(), "fixture-attachment"),
                    Some(false) => {
                        let error = result.unwrap_err();
                        assert_eq!(error.to_string(), "upload rejected");
                        assert!(!super::super::outcome_unknown(&error));
                    }
                    None => assert!(super::super::outcome_unknown(&result.unwrap_err())),
                }
                assert_eq!(endpoint.is_revoked(), retire_lease);
            }
        }
    }

    #[test]
    fn upload_receipts_check_source_identity_but_accept_daemon_preview_policy() {
        let wrong_digest: fn(&mut AttachmentDescriptor) = |attachment| {
            attachment.file.as_mut().unwrap().sha256 = "0".repeat(64);
        };
        let cases = [
            (false, None),
            (true, None),
            (false, Some(wrong_digest)),
            (true, Some(wrong_digest)),
            (
                true,
                Some(|attachment| {
                    attachment.file.as_mut().unwrap().session_id = "another-session".into();
                }),
            ),
            (
                true,
                Some(|attachment| {
                    attachment.media_type = AttachmentMediaType::Png;
                }),
            ),
        ];
        for (after_fin, mismatch) in cases {
            let directory = tempfile::tempdir().unwrap();
            let source = directory.path().join("source.txt");
            std::fs::write(&source, b"abc").unwrap();
            let socket = directory.path().join("file.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let endpoint = file_endpoint(LocalConnector(socket));
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                assert!(matches!(
                    file_request(&mut stream),
                    ChannelRequest::BeginFile { .. }
                ));
                if after_fin {
                    stream
                        .write_all(&payload_response(bulk::Admission::Ready.into_payload()))
                        .unwrap();
                    bulk::receive(&mut stream, &mut std::io::sink(), 3).unwrap();
                }
                let mut attachment = file_attachment();
                attachment.file.as_mut().unwrap().download_only = true;
                if let Some(alter) = mismatch {
                    alter(&mut attachment);
                }
                stream
                    .write_all(&payload_response(attachment_response(attachment)))
                    .unwrap();
                assert_eq!(stream.read(&mut [0]).unwrap(), 0);
            });
            let result = upload_fixture(&endpoint, &source, &CancellationToken::new(), |_| {});
            server.join().unwrap();
            if mismatch.is_none() {
                let attachment = result.unwrap();
                assert!(attachment.file.unwrap().download_only);
                continue;
            }
            let error = result.unwrap_err();
            assert_eq!(super::super::outcome_unknown(&error), after_fin);
            if !after_fin {
                assert_eq!(
                    error.to_string(),
                    "upload key already finalized for a different source"
                );
            }
        }
    }

    #[test]
    fn status_and_resolve_close_inflight_requests_on_cancellation() {
        for status in [false, true] {
            for retire_lease in [false, true] {
                let directory = tempfile::tempdir().unwrap();
                let socket = directory.path().join("file.sock");
                let listener = UnixListener::bind(&socket).unwrap();
                let endpoint = file_endpoint(LocalConnector(socket));
                let lease = endpoint.lease.clone();
                let cancel = CancellationToken::new();
                let server_cancel = cancel.clone();
                let server = thread::spawn(move || {
                    let (mut stream, _) = listener.accept().unwrap();
                    let request = file_request(&mut stream);
                    assert!(if status {
                        matches!(request, ChannelRequest::FileStatus { .. })
                    } else {
                        matches!(request, ChannelRequest::ResolveAttachment { .. })
                    });
                    if retire_lease {
                        lease.revoke();
                    } else {
                        server_cancel.cancel();
                    }
                    assert_eq!(stream.read(&mut [0]).unwrap(), 0);
                });
                let channel = ChannelId("fixture-channel".into());
                let client = TransferClient::User(&endpoint);
                if status {
                    client.status(&channel, "fixture-key", &cancel).unwrap_err();
                } else {
                    client
                        .resolve(&channel, &file_attachment().id, &cancel)
                        .unwrap_err();
                }
                server.join().unwrap();
                assert_eq!(endpoint.is_revoked(), retire_lease);
            }
        }
    }

    #[test]
    fn remote_download_collision_uses_authorization_without_opening_bulk_read() {
        struct RemoteFileConnector(LocalConnector);
        impl Connector for RemoteFileConnector {
            fn connect(&self, purpose: ConnectionPurpose) -> Result<UnixStream> {
                self.0.connect(purpose)
            }

            fn connect_async<'a>(
                &'a self,
                purpose: ConnectionPurpose,
                cancellation: &'a CancellationToken,
            ) -> Pin<Box<dyn Future<Output = Result<UnixStream>> + Send + 'a>> {
                self.0.connect_async(purpose, cancellation)
            }

            fn remote(&self) -> bool {
                true
            }
        }

        for authorized in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let dest = directory.path().join("existing.txt");
            std::fs::write(&dest, b"keep").unwrap();
            let socket = directory.path().join("file.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let endpoint = file_endpoint(RemoteFileConnector(LocalConnector(socket)));
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                assert!(matches!(
                    file_request(&mut stream),
                    ChannelRequest::ResolveAttachment { .. }
                ));
                stream
                    .write_all(&reply(Response {
                        version: PROTOCOL_VERSION,
                        ok: authorized,
                        result: authorized.then(|| attachment_response(file_attachment())),
                        error: (!authorized).then(|| "attachment is not readable".into()),
                        failure: None,
                    }))
                    .unwrap();
                listener.set_nonblocking(true).unwrap();
                assert!(matches!(listener.accept(), Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock));
            });
            let error = TransferClient::User(&endpoint)
                .download(
                    &ChannelId("fixture-channel".into()),
                    &file_attachment().id,
                    &dest,
                    false,
                    &CancellationToken::new(),
                )
                .unwrap_err();
            server.join().unwrap();
            if authorized {
                assert_eq!(
                    error.downcast_ref::<std::io::Error>().unwrap().kind(),
                    std::io::ErrorKind::AlreadyExists
                );
            } else {
                assert_eq!(error.to_string(), "attachment is not readable");
            }
            assert_eq!(std::fs::read(&dest).unwrap(), b"keep");
        }
    }

    #[test]
    fn lease_retirement_before_upload_fin_cancels_the_transfer() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.txt");
        std::fs::write(&source, b"payload").unwrap();
        let socket = directory.path().join("file.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let endpoint = file_endpoint(LocalConnector(socket));
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            file_request(&mut stream);
            stream
                .write_all(&payload_response(bulk::Admission::Ready.into_payload()))
                .unwrap();
            assert!(bulk::receive(&mut stream, &mut std::io::sink(), 7).is_err());
        });
        let error = upload_fixture(&endpoint, &source, &CancellationToken::new(), |_| {
            endpoint.lease.revoke();
        })
        .unwrap_err();
        assert!(!super::super::outcome_unknown(&error));
        server.join().unwrap();
    }

    #[test]
    fn session_stop_receipt_drains_after_attachment_retirement() {
        use bkpr_protocol::administration as admin;

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("stop.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let endpoint = stop_endpoint(&socket);
        let lease = endpoint.lease.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            assert_eq!(
                admin::read_request(&mut stream).unwrap(),
                admin::Request::Stop {
                    expected: admin::Identity::Session {
                        daemon_id: session().daemon_id,
                        session_id: session().session_id,
                        session_instance_id: session().session_instance_id,
                    },
                }
            );
            lease.revoke();
            admin::write_response(&mut stream, &admin::Response::Stopped {}).unwrap();
        });
        endpoint.stop_session(&session()).unwrap();
        server.join().unwrap();
        assert!(endpoint.is_revoked());
        assert!(endpoint.lease.state.lock().unwrap().requests.is_empty());
    }

    #[test]
    fn session_stop_failure_never_claims_success_or_replays_the_mutation() {
        use bkpr_protocol::administration as admin;

        for response in [
            None,
            Some(admin::Response::Rejected {
                error: "cleanup persistence failed".into(),
            }),
            Some(admin::Response::Identified {
                identity: admin::Identity::Host {
                    daemon_id: session().daemon_id,
                },
            }),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("stop.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let server_listener = listener.try_clone().unwrap();
            let unknown = !matches!(response, Some(admin::Response::Rejected { .. }));
            let server = thread::spawn(move || {
                let (mut stream, _) = server_listener.accept().unwrap();
                admin::read_request(&mut stream).unwrap();
                if let Some(response) = response {
                    admin::write_response(&mut stream, &response).unwrap();
                }
            });
            let endpoint = stop_endpoint(&socket);
            let error = endpoint.stop_session(&session()).unwrap_err();
            server.join().unwrap();
            assert_eq!(super::super::outcome_unknown(&error), unknown);
            assert!(endpoint.lease.state.lock().unwrap().requests.is_empty());
            listener.set_nonblocking(true).unwrap();
            assert!(matches!(listener.accept(), Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock));
        }
    }

    #[test]
    fn unregistered_requests_keep_the_selected_reply_support() {
        for asynchronous in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("admin.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let frame =
                    wire::read_frame(&mut stream, wire::Kind::Request, wire::MAX_REQUEST).unwrap();
                let (_, support) =
                    wire::decode_request_with_reply_support(&frame, &mut |_| Ok(())).unwrap();
                stream.write_all(&response(serde_json::json!({}))).unwrap();
                support
            });
            let endpoint = Endpoint::admin(&socket).with_chat_panes();
            if asynchronous {
                endpoint
                    .checked_cancellable(Operation::Inspect, &CancellationToken::new())
                    .unwrap();
            } else {
                endpoint.checked(Operation::Inspect).unwrap();
            }
            let support = server.join().unwrap();
            assert!(support.chat_panes, "asynchronous: {asynchronous}");
            assert!(!support.graphical_panes);
        }
    }

    #[test]
    fn session_stop_requires_live_registered_authority_before_dispatch() {
        for revoked in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("stop.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let endpoint = if revoked {
                let endpoint = stop_endpoint(&socket);
                endpoint.lease.revoke();
                endpoint
            } else {
                Endpoint::admin(&socket)
            };
            let error = endpoint.stop_session(&session()).unwrap_err();
            assert_eq!(detached_before_dispatch(&error), revoked);
            assert!(!super::super::outcome_unknown(&error));
            listener.set_nonblocking(true).unwrap();
            assert!(matches!(listener.accept(), Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock));
        }
    }

    #[test]
    fn source_capture_resolves_relative_raw_paths_and_preserves_intentional_absence() {
        use std::os::unix::ffi::OsStringExt;
        assert_eq!(capture_agent_socket(None).unwrap(), None);
        assert_eq!(capture_agent_socket(Some(OsString::new())).unwrap(), None);
        let relative = OsString::from_vec(b"agent-\xff.sock".to_vec());
        let captured = capture_agent_socket(Some(relative.clone())).unwrap();
        assert_eq!(
            captured,
            Some(std::env::current_dir().unwrap().join(relative))
        );
        let absolute = OsString::from_vec(b"/private/agent-\xfe.sock".to_vec());
        assert_eq!(
            capture_agent_socket(Some(absolute.clone())).unwrap(),
            Some(PathBuf::from(absolute))
        );
    }

    fn session() -> SessionInfo {
        SessionInfo {
            name: "../exact session 🐈".into(),
            session_id: "persistent-session".into(),
            daemon_id: "daemon-incarnation".into(),
            session_instance_id: "session-instance".into(),
        }
    }

    fn reply(response: Response) -> Vec<u8> {
        let mut codec = Codec::new();
        wire::encode_frame(Kind::Response, codec.encode_response(&response).unwrap()).unwrap()
    }

    fn response(result: Value) -> Vec<u8> {
        payload_response(result.into())
    }

    fn payload_response(result: Payload) -> Vec<u8> {
        reply(Response {
            version: PROTOCOL_VERSION,
            ok: true,
            result: Some(result),
            error: None,
            failure: None,
        })
    }

    fn detached(reason: &str) -> Vec<u8> {
        let mut codec = Codec::new();
        wire::encode_frame(
            Kind::ClientEvent,
            codec
                .encode_client_event(&ClientEvent {
                    event: "client_detached".into(),
                    reason: reason.into(),
                })
                .unwrap(),
        )
        .unwrap()
    }

    fn lifecycle_pair() -> (RegisteredClient, UnixStream) {
        let (lifetime, server) = UnixStream::pair().unwrap();
        lifetime.set_nonblocking(true).unwrap();
        (
            RegisteredClient {
                endpoint: Endpoint::unmanaged(Path::new("unused.sock")),
                session: session(),
                lifetime: Some(lifetime),
                lifecycle: Lifecycle::Active,
                pending: Vec::new(),
                role_events: RoleInvalidation::default(),
                activation_attempted: false,
                agent_socket: None,
            },
            server,
        )
    }

    #[test]
    fn authoritative_retirement_before_activation_is_not_a_reconnect_failure() {
        for (reason, retired) in [
            ("takeover", true),
            ("shutdown", true),
            ("owner_exited", false),
            ("disconnected", false),
        ] {
            for cancellable in [false, true] {
                let (mut client, mut server) = lifecycle_pair();
                server.write_all(&detached(reason)).unwrap();
                let error = if cancellable {
                    client.activate_cancellable(false, &tokio_util::sync::CancellationToken::new())
                } else {
                    client.activate_once(false)
                }
                .unwrap_err();
                assert_eq!(
                    error.is::<NativeRetirement>(),
                    retired,
                    "{reason}; cancellable={cancellable}"
                );
                assert!(client.endpoint().is_revoked());
            }
        }
    }

    #[test]
    fn fragmented_lifecycle_header_and_payload_preserve_authoritative_shutdown() {
        let (mut client, mut server) = lifecycle_pair();
        let bytes = detached("shutdown");
        for fragment in bytes[..bytes.len() - 1].chunks(3) {
            server.write_all(fragment).unwrap();
            assert_eq!(client.poll_lifecycle().unwrap(), Lifecycle::Active);
            assert!(!client.endpoint().is_revoked());
        }
        server.write_all(&bytes[bytes.len() - 1..]).unwrap();
        assert_eq!(
            client.poll_lifecycle().unwrap(),
            Lifecycle::Detached {
                reason: "shutdown".into()
            }
        );
        assert!(client.endpoint().is_revoked());
        assert!(client.endpoint().session_ended());
    }

    #[test]
    fn invalid_lifecycle_frames_fail_closed_without_claiming_shutdown() {
        let mut codec = Codec::new();
        let oversized = ClientEvent {
            event: "client_detached".into(),
            reason: "x".repeat(MAX_LIFETIME_PAYLOAD),
        };
        let cases = [
            wire::encode_frame(Kind::Response, &[0]).unwrap(),
            wire::encode_frame(Kind::ClientEvent, &[0]).unwrap(),
            wire::encode_frame(
                Kind::ClientEvent,
                codec.encode_client_event(&oversized).unwrap(),
            )
            .unwrap()[..wire::HEADER_LEN]
                .to_vec(),
        ];
        for bytes in cases {
            let (mut client, mut server) = lifecycle_pair();
            server.write_all(&bytes).unwrap();
            assert!(client.poll_lifecycle().is_err());
            assert!(client.endpoint().is_revoked());
            assert!(!client.endpoint().session_ended());
            assert_eq!(client.poll_lifecycle().unwrap(), Lifecycle::TransportClosed);
        }
    }

    fn registration(session: SessionInfo) -> Value {
        serde_json::json!({
            "client": {"client_id": "attachment", "token": "test-only-secret"},
            "session": session,
        })
    }

    fn read_request(stream: &mut UnixStream) -> Request {
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let bytes = wire::read_frame(stream, Kind::Request, wire::MAX_REQUEST).unwrap();
        wire::decode_request(&bytes).unwrap()
    }

    fn fixture(
        run: impl FnOnce(UnixStream, UnixListener) + Send + 'static,
    ) -> (tempfile::TempDir, PathBuf, thread::JoinHandle<()>) {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("client.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            {
                let (mut discovery, _) = listener.accept().unwrap();
                assert!(matches!(
                    read_request(&mut discovery).operation,
                    Operation::SessionInfo
                ));
                discovery
                    .write_all(&response(serde_json::json!({"session": session()})))
                    .unwrap();
            }
            let (mut lifetime, _) = listener.accept().unwrap();
            let Operation::ClientRegister {
                session_id,
                daemon_id,
                session_instance_id,
            } = read_request(&mut lifetime).operation
            else {
                panic!("expected dedicated client registration");
            };
            assert_eq!(session_id, session().session_id);
            assert_eq!(daemon_id, session().daemon_id);
            assert_eq!(session_instance_id, session().session_instance_id);
            run(lifetime, listener);
        });
        (directory, socket, server)
    }

    #[test]
    fn registration_preserves_coalesced_takeover_and_revokes_endpoint_clones() {
        let (finish, finished) = mpsc::channel();
        let (_directory, socket, server) = fixture(move |mut lifetime, _| {
            let mut bytes = response(registration(session()));
            bytes.extend_from_slice(&detached("takeover"));
            lifetime.write_all(&bytes).unwrap();
            // Keep the descriptor open: EOF must not conceal an ACK reader
            // accidentally swallowing the coalesced lifecycle event.
            finished.recv_timeout(Duration::from_secs(3)).unwrap();
        });
        let mut client = RegisteredClient::register_with_agent_socket(&socket, None).unwrap();
        let endpoint = client.endpoint().clone();
        assert_eq!(client.session(), &session());
        assert_eq!(
            client.poll_lifecycle().unwrap(),
            Lifecycle::Detached {
                reason: "takeover".into()
            }
        );
        assert!(endpoint.checked(Operation::Inspect).is_err());
        assert!(client.activate_once(true).is_err());
        finish.send(()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn registration_rejects_changed_host_or_session_instance_without_activation() {
        for session_reopened in [false, true] {
            let (_directory, socket, server) = fixture(move |mut lifetime, listener| {
                let mut changed = session();
                if session_reopened {
                    changed.session_instance_id = "replacement-session-instance".into();
                } else {
                    changed.daemon_id = "replacement-daemon".into();
                }
                lifetime
                    .write_all(&response(registration(changed)))
                    .unwrap();
                let mut byte = [0];
                assert_eq!(lifetime.read(&mut byte).unwrap(), 0);
                listener.set_nonblocking(true).unwrap();
                assert!(
                    matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
                );
            });
            assert!(RegisteredClient::register_with_agent_socket(&socket, None).is_err());
            server.join().unwrap();
        }
    }
    #[test]
    fn pinned_connector_registers_exact_welcome_identity_without_reprobing() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("pinned.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut lifetime, _) = listener.accept().unwrap();
            let Operation::ClientRegister {
                session_id,
                daemon_id,
                session_instance_id,
            } = read_request(&mut lifetime).operation
            else {
                panic!("pinned registration must not re-probe SessionInfo");
            };
            assert_eq!(session_id, session().session_id);
            assert_eq!(daemon_id, session().daemon_id);
            assert_eq!(session_instance_id, session().session_instance_id);
            let mut replacement = session();
            replacement.session_instance_id = "replacement-session-instance".into();
            lifetime
                .write_all(&response(registration(replacement)))
                .unwrap();
            let mut byte = [0];
            assert_eq!(lifetime.read(&mut byte).unwrap(), 0);
            listener.set_nonblocking(true).unwrap();
            assert!(
                matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
            );
        });
        assert!(
            RegisteredClient::register_connector(Arc::new(LocalConnector(socket)), session(), None)
                .is_err()
        );
        server.join().unwrap();
    }

    #[test]
    fn remote_endpoint_rejects_harness_and_agent_envelopes_before_opening_stream() {
        struct NoAuthority;
        impl Connector for NoAuthority {
            fn remote(&self) -> bool {
                true
            }
            fn connect(&self, _: ConnectionPurpose) -> Result<UnixStream> {
                panic!("authority must be rejected before connecting");
            }
            fn connect_async<'a>(
                &'a self,
                purpose: ConnectionPurpose,
                _cancellation: &'a tokio_util::sync::CancellationToken,
            ) -> Pin<Box<dyn Future<Output = Result<UnixStream>> + Send + 'a>> {
                Box::pin(async move { self.connect(purpose) })
            }
        }
        let endpoint = Endpoint::from_connector(Arc::new(NoAuthority), None, None);
        for operation in [
            Operation::HarnessBegin {
                kind: bkpr_protocol::HarnessKind::Omp,
            },
            Operation::HarnessContext {
                launch_id: "copied".into(),
                token: "copied".into(),
            },
            Operation::Agent {
                launch_id: "copied".into(),
                token: "copied".into(),
                guard: None,
                request: bkpr_protocol::AgentRequest::Whoami { detail: false },
            },
        ] {
            assert!(endpoint.checked(operation).is_err());
        }
    }

    #[test]
    fn activation_publishes_source_or_absence_once_under_authority() {
        use std::os::unix::ffi::OsStringExt;
        let raw_path = PathBuf::from(OsString::from_vec(b"/private/agent-\xff.sock".to_vec()));
        for source in [None, Some(raw_path)] {
            let expected_source = source.clone();
            let (finish, finished) = mpsc::channel();
            let (_directory, socket, server) = fixture(move |mut lifetime, listener| {
                lifetime
                    .write_all(&response(registration(session())))
                    .unwrap();
                let (mut control, _) = listener.accept().unwrap();
                let Operation::Client { authority, request } = read_request(&mut control).operation
                else {
                    panic!("managed activation must carry explicit authority");
                };
                assert!(
                    authority.client_id == "attachment" && authority.token == "test-only-secret"
                );
                let Operation::ClientActivate {
                    detach_others,
                    agent_socket,
                    widgets: false,
                } = *request
                else {
                    panic!("expected activation");
                };
                assert!(detach_others);
                assert_eq!(agent_socket, expected_source);
                control
                    .write_all(&response(
                        serde_json::json!({"activated":true,"already_active":false}),
                    ))
                    .unwrap();
                finished.recv_timeout(Duration::from_secs(3)).unwrap();
                listener.set_nonblocking(true).unwrap();
                assert!(
                    matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
                );
            });
            let mut client = RegisteredClient::register_with_agent_socket(&socket, source).unwrap();
            assert_eq!(client.poll_lifecycle().unwrap(), Lifecycle::Active);
            client.activate_once(true).unwrap();
            assert!(client.activate_once(true).is_err());
            finish.send(()).unwrap();
            server.join().unwrap();
        }
    }

    #[test]
    fn ambiguous_activation_failure_is_not_replayed() {
        let (finish, finished) = mpsc::channel();
        let (_directory, socket, server) = fixture(move |mut lifetime, listener| {
            lifetime
                .write_all(&response(registration(session())))
                .unwrap();
            let (mut control, _) = listener.accept().unwrap();
            let Operation::Client { request, .. } = read_request(&mut control).operation else {
                panic!("managed activation must carry explicit authority");
            };
            assert!(matches!(*request, Operation::ClientActivate { .. }));
            drop(control);
            finished.recv_timeout(Duration::from_secs(3)).unwrap();
            listener.set_nonblocking(true).unwrap();
            assert!(
                matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
            );
        });
        let mut client = RegisteredClient::register_with_agent_socket(&socket, None).unwrap();
        let error = client.activate_once(true).unwrap_err();
        assert!(super::super::outcome_unknown(&error));
        assert!(client.activate_once(true).is_err());
        finish.send(()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn lifetime_eof_cancels_inflight_request_and_blocks_later_dispatch() {
        let (accepted, observed) = mpsc::channel();
        let (finish, finished) = mpsc::channel();
        let (_directory, socket, server) = fixture(move |mut lifetime, listener| {
            lifetime
                .write_all(&response(registration(session())))
                .unwrap();
            let (mut control, _) = listener.accept().unwrap();
            assert!(matches!(
                read_request(&mut control).operation,
                Operation::Client { .. }
            ));
            lifetime.shutdown(std::net::Shutdown::Both).unwrap();
            drop(lifetime);
            accepted.send(()).unwrap();
            // Cancellation closes the request connection, rather than waiting
            // for the normal 15-second transport response deadline.
            let mut byte = [0];
            assert_eq!(control.read(&mut byte).unwrap(), 0);
            finished.recv_timeout(Duration::from_secs(3)).unwrap();
            listener.set_nonblocking(true).unwrap();
            assert!(
                matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
            );
        });
        let mut client = RegisteredClient::register_with_agent_socket(&socket, None).unwrap();
        let endpoint = client.endpoint().clone();
        let worker_endpoint = endpoint.clone();
        let worker = thread::spawn(move || worker_endpoint.checked(Operation::Inspect));
        observed.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(client.poll_lifecycle().unwrap(), Lifecycle::TransportClosed);
        let error = worker.join().unwrap().unwrap_err();
        assert!(super::super::outcome_unknown(&error));
        assert!(!detached_before_dispatch(&error));
        assert!(!super::super::expected_shutdown(
            &error,
            endpoint.session_ended()
        ));
        let error = endpoint
            .checked(Operation::Inspect)
            .unwrap_err()
            .context("queued operation");
        assert!(!super::super::outcome_unknown(&error));
        assert!(detached_before_dispatch(&error));
        finish.send(()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn dropping_lifetime_closes_attachment_despite_retained_endpoint() {
        let (_directory, socket, server) = fixture(|mut lifetime, listener| {
            lifetime
                .write_all(&response(registration(session())))
                .unwrap();
            let mut byte = [0];
            assert_eq!(lifetime.read(&mut byte).unwrap(), 0);
            listener.set_nonblocking(true).unwrap();
            assert!(
                matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
            );
        });
        let client = RegisteredClient::register_with_agent_socket(&socket, None).unwrap();
        let endpoint = client.endpoint().clone();
        drop(client);
        assert!(endpoint.checked(Operation::Inspect).is_err());
        server.join().unwrap();
    }

    #[test]
    fn display_stream_keeps_coalesced_rfb_bytes_and_ends_on_attachment_drop() {
        use bkpr_protocol::display::{
            DisplayAction, DisplayRequest, DisplayResponse, DisplayTarget,
        };
        use tokio::io::AsyncReadExt;

        let target = DisplayTarget {
            session_instance_id: session().session_instance_id,
            pane_id: "graphical-pane".into(),
            source_id: "source".into(),
            source_generation: 19,
        };
        let expected = target.clone();
        let (_directory, socket, server) = fixture(move |mut lifetime, listener| {
            lifetime
                .write_all(&response(registration(session())))
                .unwrap();
            let (mut viewer, _) = listener.accept().unwrap();
            let Operation::Client { request, .. } = read_request(&mut viewer).operation else {
                panic!("display stream did not arrive on the registered endpoint");
            };
            assert!(matches!(*request, Operation::Display {
                request: DisplayRequest { target, action: DisplayAction::Open {} }
            } if target == expected));
            let mut bytes = payload_response(Payload::Display(DisplayResponse::Opened {
                geometry: None,
                supports_wheel_notch: false,
            }));
            bytes.extend_from_slice(b"RFB 003.008\n");
            viewer.write_all(&bytes).unwrap();
            assert_eq!(viewer.read(&mut [0]).unwrap(), 0);
        });
        let client = RegisteredClient::register_with_agent_socket(&socket, None).unwrap();
        let endpoint = client.endpoint().clone();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let cancel = CancellationToken::new();
            let mut viewer = endpoint
                .open_display(target.clone(), &cancel)
                .await
                .unwrap();
            let mut header = [0; 12];
            viewer.read_exact(&mut header).await.unwrap();
            assert_eq!(&header, b"RFB 003.008\n");
            drop(client);
            assert_eq!(viewer.read(&mut [0]).await.unwrap(), 0);
            assert!(
                endpoint
                    .open_display(target, &cancel)
                    .await
                    .err()
                    .is_some_and(|error| { detached_before_dispatch(&error) })
            );
        });
        server.join().unwrap();
    }

    #[test]
    fn authoritative_shutdown_cancels_observation_without_claiming_dispatch_rejection() {
        let (accepted, observed) = mpsc::channel();
        let (_directory, socket, server) = fixture(move |mut lifetime, listener| {
            lifetime
                .write_all(&response(registration(session())))
                .unwrap();
            let (mut control, _) = listener.accept().unwrap();
            assert!(matches!(
                read_request(&mut control).operation,
                Operation::Client { .. }
            ));
            lifetime.write_all(&detached("shutdown")).unwrap();
            accepted.send(()).unwrap();
            let mut byte = [0];
            assert_eq!(control.read(&mut byte).unwrap(), 0);
        });
        let mut client = RegisteredClient::register_with_agent_socket(&socket, None).unwrap();
        let endpoint = client.endpoint().clone();
        let worker_endpoint = endpoint.clone();
        let worker = thread::spawn(move || worker_endpoint.checked(Operation::Inspect));
        observed.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            client.poll_lifecycle().unwrap(),
            Lifecycle::Detached {
                reason: "shutdown".into()
            }
        );
        let error = worker.join().unwrap().unwrap_err();
        assert!(super::super::outcome_unknown(&error));
        assert!(!super::super::shutdown_not_dispatched(&error));
        assert!(super::super::expected_shutdown(
            &error,
            endpoint.session_ended()
        ));
        server.join().unwrap();
    }

    #[test]
    fn accepted_mutation_receipts_survive_authoritative_shutdown() {
        for outcome in ["committed", "failed", "unknown"] {
            let (accepted, observed) = mpsc::channel();
            let (release, released) = mpsc::channel();
            let (_directory, socket, server) = fixture(move |mut lifetime, listener| {
                lifetime
                    .write_all(&response(registration(session())))
                    .unwrap();
                let (mut control, _) = listener.accept().unwrap();
                assert!(matches!(
                    read_request(&mut control).operation,
                    Operation::Client { .. }
                ));
                lifetime.write_all(&detached("shutdown")).unwrap();
                accepted.send(()).unwrap();
                released.recv_timeout(Duration::from_secs(3)).unwrap();
                let reply = match outcome {
                    "committed" => response(serde_json::json!({"committed_name":"renamed"})),
                    _ => reply(Response {
                        version: PROTOCOL_VERSION,
                        ok: false,
                        result: None,
                        error: Some("durable mutation failed".into()),
                        failure: (outcome == "unknown").then_some(
                            bkpr_protocol::RequestFailure::SessionClosing {
                                outcome: bkpr_protocol::RequestOutcome::Unknown,
                            },
                        ),
                    }),
                };
                control.write_all(&reply).unwrap();
                listener.set_nonblocking(true).unwrap();
                assert!(
                    matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
                );
            });
            let mut client = RegisteredClient::register_with_agent_socket(&socket, None).unwrap();
            let endpoint = client.endpoint().clone();
            let worker_endpoint = endpoint.clone();
            let worker = thread::spawn(move || {
                worker_endpoint.checked(Operation::WorkspaceRename {
                    workspace_id: "owned-workspace".into(),
                    expected_revision: 7,
                    name: "renamed".into(),
                })
            });
            observed.recv_timeout(Duration::from_secs(3)).unwrap();
            assert_eq!(
                client.poll_lifecycle().unwrap(),
                Lifecycle::Detached {
                    reason: "shutdown".into()
                }
            );
            release.send(()).unwrap();
            match worker.join().unwrap() {
                Ok(value) => {
                    assert_eq!(outcome, "committed");
                    assert_eq!(value["committed_name"], "renamed");
                }
                Err(error) => {
                    assert_ne!(outcome, "committed");
                    assert_eq!(super::super::outcome_unknown(&error), outcome == "unknown");
                    assert!(!super::super::expected_shutdown(
                        &error,
                        endpoint.session_ended()
                    ));
                }
            }
            server.join().unwrap();
        }
    }
    #[test]
    fn lifecycle_events_preserve_intentional_reason_while_eof_is_transport_loss() {
        for reason in ["takeover", "shutdown", "detached"] {
            let (mut client, mut server) = lifecycle_pair();
            server.write_all(&detached(reason)).unwrap();
            drop(server);
            let expected = Lifecycle::Detached {
                reason: reason.into(),
            };
            assert_eq!(client.poll_lifecycle().unwrap(), expected);
            assert_eq!(client.poll_lifecycle().unwrap(), expected);
            assert!(client.endpoint().is_revoked());
        }
        let (mut client, server) = lifecycle_pair();
        drop(server);
        assert_eq!(client.poll_lifecycle().unwrap(), Lifecycle::TransportClosed);
        assert_eq!(client.poll_lifecycle().unwrap(), Lifecycle::TransportClosed);
        assert!(!client.endpoint().session_ended());
    }

    #[test]
    fn role_events_do_not_revoke_the_attachment_or_hide_a_later_detach() {
        use bkpr_protocol::roles::RoleEvent;

        let (mut client, mut server) = lifecycle_pair();
        let mut codec = Codec::new();
        for (kind, revision) in [
            (RoleEventKind::Approvals, 4),
            (RoleEventKind::Roster, 5),
            (RoleEventKind::Approvals, 6),
        ] {
            let event = ClientEvent::roles_changed(RoleEvent { revision, kind });
            wire::write_frame(
                &mut server,
                Kind::ClientEvent,
                codec.encode_client_event(&event).unwrap(),
            )
            .unwrap();
        }
        assert_eq!(client.poll_lifecycle().unwrap(), Lifecycle::Active);
        let updates = client.take_role_events();
        assert!(updates.roster);
        assert_eq!(updates.approvals, Some(6));
        assert!(!client.endpoint().is_revoked());

        server.write_all(&detached("shutdown")).unwrap();
        assert_eq!(
            client.poll_lifecycle().unwrap(),
            Lifecycle::Detached {
                reason: "shutdown".into(),
            }
        );
        assert!(client.endpoint().is_revoked());
    }

    #[test]
    fn buffered_native_transport_cleanup_events_are_recoverable_not_user_detach() {
        for reason in ["disconnected", "owner_exited"] {
            let (mut client, mut server) = lifecycle_pair();
            server.write_all(&detached(reason)).unwrap();
            // The event is already buffered while this endpoint is still open:
            // classification cannot depend on local timeout/EOF winning a race.
            assert_eq!(client.poll_lifecycle().unwrap(), Lifecycle::TransportClosed);
            assert_eq!(client.poll_lifecycle().unwrap(), Lifecycle::TransportClosed);
            assert!(client.endpoint().is_revoked());
            assert!(!client.endpoint().session_ended());
        }
    }

    #[test]
    fn unknown_native_detach_reason_preserves_explicit_retirement_without_inventing_intent() {
        let (mut client, mut server) = lifecycle_pair();
        server
            .write_all(&detached("unknown-future-reason"))
            .unwrap();
        assert_eq!(
            client.poll_lifecycle().unwrap(),
            Lifecycle::Detached {
                reason: "unknown-future-reason".into(),
            }
        );
        assert_eq!(
            client.poll_lifecycle().unwrap(),
            Lifecycle::Detached {
                reason: "unknown-future-reason".into(),
            }
        );
        assert!(client.endpoint().is_revoked());
        assert!(!client.endpoint().session_ended());
    }

    #[test]
    fn cancellation_interrupts_registration_read_without_waiting_for_native_timeout() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("native.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (accepted, accepted_rx) = mpsc::sync_channel(1);
        let server = thread::spawn(move || {
            let (mut probe, _) = listener.accept().unwrap();
            assert!(matches!(
                read_request(&mut probe).operation,
                Operation::SessionInfo
            ));
            probe
                .write_all(&response(serde_json::json!({"session": session()})))
                .unwrap();
            let (mut lifetime, _) = listener.accept().unwrap();
            assert!(matches!(
                read_request(&mut lifetime).operation,
                Operation::ClientRegister { .. }
            ));
            accepted.send(()).unwrap();
            let mut byte = [0];
            assert_eq!(lifetime.read(&mut byte).unwrap(), 0);
        });
        let cancellation = tokio_util::sync::CancellationToken::new();
        let worker_cancellation = cancellation.clone();
        let (completed, completed_rx) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let result = RegisteredClient::register_cancellable(&socket, &worker_cancellation);
            completed.send(result.map(|_| ())).unwrap();
        });
        accepted_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        cancellation.cancel();
        let error = completed_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .unwrap_err();
        assert!(format!("{error:#}").contains("registration cancelled"));
        worker.join().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn cancellable_registration_rejects_reopened_session_authority() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("native.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut probe, _) = listener.accept().unwrap();
            assert!(matches!(
                read_request(&mut probe).operation,
                Operation::SessionInfo
            ));
            probe
                .write_all(&response(serde_json::json!({"session": session()})))
                .unwrap();
            let (mut lifetime, _) = listener.accept().unwrap();
            let request = read_request(&mut lifetime);
            assert!(
                matches!(request.operation, Operation::ClientRegister { daemon_id, session_instance_id, .. }
                if daemon_id == session().daemon_id && session_instance_id == session().session_instance_id)
            );
            let mut replacement = session();
            replacement.session_instance_id = "replacement-session-instance".into();
            lifetime
                .write_all(&response(registration(replacement)))
                .unwrap();
            let mut byte = [0];
            assert_eq!(lifetime.read(&mut byte).unwrap(), 0);
        });
        assert!(
            RegisteredClient::register_cancellable(
                &socket,
                &tokio_util::sync::CancellationToken::new(),
            )
            .is_err()
        );
        server.join().unwrap();
    }

    #[test]
    fn cancelled_activation_keeps_unknown_outcome_and_cannot_be_replayed() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("native.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (accepted, accepted_rx) = mpsc::sync_channel(1);
        let server = thread::spawn(move || {
            let (mut probe, _) = listener.accept().unwrap();
            read_request(&mut probe);
            probe
                .write_all(&response(serde_json::json!({"session": session()})))
                .unwrap();
            let (mut lifetime, _) = listener.accept().unwrap();
            read_request(&mut lifetime);
            lifetime
                .write_all(&response(registration(session())))
                .unwrap();
            let (mut activation, _) = listener.accept().unwrap();
            let request = read_request(&mut activation);
            assert!(
                matches!(request.operation, Operation::Client { request, .. }
                if matches!(*request, Operation::ClientActivate { detach_others: true, .. }))
            );
            accepted.send(()).unwrap();
            let mut byte = [0];
            assert_eq!(activation.read(&mut byte).unwrap(), 0);
        });
        let cancellation = tokio_util::sync::CancellationToken::new();
        let worker_cancellation = cancellation.clone();
        let (completed, completed_rx) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let mut client =
                RegisteredClient::register_cancellable(&socket, &worker_cancellation).unwrap();
            let error = client
                .activate_cancellable(true, &worker_cancellation)
                .unwrap_err();
            assert!(super::super::outcome_unknown(&error));
            assert!(client.activate_once(true).is_err());
            completed.send(()).unwrap();
        });
        accepted_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        cancellation.cancel();
        completed_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        worker.join().unwrap();
        server.join().unwrap();
    }
    #[test]
    fn abandoned_late_registration_completion_releases_lifetime_without_activation() {
        let (_directory, socket, server) = fixture(move |mut lifetime, listener| {
            lifetime
                .write_all(&response(registration(session())))
                .unwrap();
            let mut byte = [0];
            assert_eq!(lifetime.read(&mut byte).unwrap(), 0);
            listener.set_nonblocking(true).unwrap();
            assert!(matches!(listener.accept(), Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock));
        });
        let (completed, abandoned) = mpsc::sync_channel(1);
        drop(abandoned);
        let worker = thread::spawn(move || {
            let client = RegisteredClient::register_cancellable(
                &socket,
                &tokio_util::sync::CancellationToken::new(),
            )
            .unwrap();
            // A completion for a retired attempt no longer has a receiver.
            // Dropping its sole owner must revoke registration, not activate.
            assert!(completed.send(client).is_err());
        });
        worker.join().unwrap();
        server.join().unwrap();
    }
    #[test]
    fn admission_observation_cancellation_closes_only_its_request_without_replay() {
        let (accepted, accepted_rx) = mpsc::sync_channel(1);
        let (finish, finish_rx) = mpsc::sync_channel(1);
        let (_directory, socket, server) = fixture(move |mut lifetime, listener| {
            lifetime
                .write_all(&response(registration(session())))
                .unwrap();
            let (mut observation, _) = listener.accept().unwrap();
            let request = read_request(&mut observation);
            assert!(
                matches!(request.operation, Operation::Client { request, .. }
                if matches!(*request, Operation::Inspect))
            );
            accepted.send(()).unwrap();
            let mut byte = [0];
            assert_eq!(observation.read(&mut byte).unwrap(), 0);
            finish_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            listener.set_nonblocking(true).unwrap();
            assert!(matches!(listener.accept(), Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock));
        });
        let mut client = RegisteredClient::register_cancellable(
            &socket,
            &tokio_util::sync::CancellationToken::new(),
        )
        .unwrap();
        let endpoint = client.endpoint().clone();
        let worker_endpoint = endpoint.clone();
        let cancellation = tokio_util::sync::CancellationToken::new();
        let worker_cancellation = cancellation.clone();
        let (completed, completed_rx) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            completed
                .send(worker_endpoint.checked_cancellable(Operation::Inspect, &worker_cancellation))
                .unwrap();
        });
        accepted_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        cancellation.cancel();
        let error = completed_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .unwrap_err();
        assert!(super::super::outcome_unknown(&error));
        assert!(
            !endpoint.is_revoked(),
            "request cancellation revoked the entire attachment"
        );
        assert_eq!(client.poll_lifecycle().unwrap(), Lifecycle::Active);
        client.cancel();
        finish.send(()).unwrap();
        worker.join().unwrap();
        server.join().unwrap();
    }
    #[test]
    fn unavailable_endpoint_is_revoked_without_address_or_dispatch_authority() {
        let endpoint = Endpoint::unavailable();
        assert!(endpoint.is_revoked());
        for operation in [
            Operation::Inspect,
            Operation::SessionInfo,
            Operation::WorkspaceRename {
                workspace_id: "must-not-dispatch".into(),
                expected_revision: 1,
                name: "unavailable".into(),
            },
        ] {
            let error = endpoint.clone().checked(operation).unwrap_err();
            assert!(detached_before_dispatch(&error));
            assert!(!super::super::outcome_unknown(&error));
        }
        let error = endpoint
            .checked_cancellable(
                Operation::Inspect,
                &tokio_util::sync::CancellationToken::new(),
            )
            .unwrap_err();
        assert!(detached_before_dispatch(&error));
        assert!(!super::super::outcome_unknown(&error));
    }
}
