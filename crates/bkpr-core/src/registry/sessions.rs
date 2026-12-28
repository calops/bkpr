use super::*;
use std::{
    os::unix::net::UnixStream,
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Serialize, Deserialize)]
struct SessionRecord {
    version: u32,
    name: String,
    session_id: String,
}

fn read_session_record(root: &Path) -> Result<Option<SessionRecord>> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join("session.json"))
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    check_file(&file)?;
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(MAX_RECORD + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX_RECORD, "session metadata limit");
    let record: SessionRecord =
        serde_json::from_slice(&bytes).context("decode session metadata")?;
    ensure!(
        record.version == 1 && Uuid::parse_str(&record.session_id).is_ok(),
        "invalid session identity"
    );
    valid_session_name(&record.name)?;
    Ok(Some(record))
}

/// Operations that daemon-owned processes may not request on the user's behalf.
/// Both the bare and the registered client route must check this.
pub(crate) fn requires_external_user(operation: &Operation) -> bool {
    matches!(
        operation,
        Operation::GraphicalAttach { .. }
            | Operation::GraphicalLaunch { .. }
            | Operation::ManagedHarnesses
            | Operation::ManagedWindowCreate { .. }
    )
}

pub(super) fn legacy_attention_session(root: &Path, key: Option<&str>) -> Result<SessionInfo> {
    let mut stored =
        read_session_record(root)?.context("missing legacy attention session identity")?;
    if let Some(key) = key {
        ensure!(
            session_key(&stored.name)? == key,
            "session directory key mismatch"
        );
    }
    stored.name.truncate(stored.name.floor_char_boundary(1024));
    // Old durable rows did not record the runtime. A non-UUID placeholder cannot
    // be confused with either of the real runtime identities allocated on open.
    Ok(SessionInfo {
        name: stored.name,
        session_id: stored.session_id,
        daemon_id: "legacy-unknown".into(),
        session_instance_id: "legacy-unknown".into(),
    })
}

pub(super) fn open_session(root: &Path, name: &str, daemon_id: &str) -> Result<SessionInfo> {
    let stored = match read_session_record(root)? {
        Some(record) => {
            ensure!(
                record.name == name,
                "state root belongs to a different session name"
            );
            record
        }
        None => {
            let record = SessionRecord {
                version: 1,
                name: name.to_owned(),
                session_id: Uuid::new_v4().to_string(),
            };
            let mut temporary = tempfile::NamedTempFile::new_in(root)?;
            serde_json::to_writer(temporary.as_file_mut(), &record)?;
            temporary.as_file_mut().flush()?;
            ensure!(
                temporary.as_file().metadata()?.len() <= MAX_RECORD,
                "session metadata limit"
            );
            temporary.as_file().sync_all()?;
            temporary.persist(root.join("session.json"))?;
            File::open(root)?.sync_all()?;
            record
        }
    };
    Ok(SessionInfo {
        name: stored.name,
        session_id: stored.session_id,
        daemon_id: daemon_id.to_owned(),
        session_instance_id: Uuid::new_v4().to_string(),
    })
}

/// Native registration or attachment authority was lost, independently of dispatch.
#[derive(Debug)]
pub(crate) struct NativeAuthorityFailure(
    pub(crate) bkpr_protocol::RequestAuthorityLoss,
    &'static str,
);

impl NativeAuthorityFailure {
    fn retired(message: &'static str) -> Self {
        Self(
            bkpr_protocol::RequestAuthorityLoss::AttachmentRetired,
            message,
        )
    }
}

impl std::fmt::Display for NativeAuthorityFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.1)
    }
}

impl std::error::Error for NativeAuthorityFailure {}

/// A managed view and its queued native work retain this revocable capability.
/// No Debug/Serialize: the token and process observer are strictly ephemeral.
pub(crate) struct ClientLease {
    pub(crate) id: String,
    token: String,
    owner: crate::transport::ClientOwner,
    lifetime: UnixStream,
    active: AtomicBool,
    activated: AtomicBool,
    detached: AtomicBool,
    session_closing: AtomicBool,
    handshake: Mutex<(bool, Option<String>)>,
    agent_socket: std::sync::OnceLock<Option<PathBuf>>,
    activation_order: std::sync::atomic::AtomicU64,
    role_events: AtomicBool,
    /// This frontend said it can show chat widgets.
    widgets: AtomicBool,
    pub(super) gui_selection: Mutex<Option<GuiSelection>>,
}
impl ClientLease {
    pub(crate) fn ensure_active(&self) -> Result<()> {
        if !self.is_active() {
            if self.session_closing.load(Ordering::Acquire) {
                return Err(SessionClosing("session is shutting down").into());
            }
            bail!("client attachment is inactive or detached");
        }
        Ok(())
    }
    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire) && !self.detached.load(Ordering::Acquire)
    }
    /// The authenticated lease secret that must not enter durable channel file metadata.
    pub(super) fn channel_token(&self) -> &str {
        &self.token
    }
    /// Checks the owner lifetime in addition to the request socket's liveness policy.
    pub(super) fn channel_connected(&self, peer_connected: impl FnOnce() -> bool) -> bool {
        self.role_connected() && peer_connected()
    }
    pub(super) fn role_connected(&self) -> bool {
        self.is_active()
            && crate::transport::lifetime_connected(&self.lifetime)
            && self.owner.is_alive()
    }
    pub(super) fn enable_role_events(&self) {
        self.role_events.store(true, Ordering::Release);
    }
    pub(super) fn role_events(&self) -> bool {
        self.role_events.load(Ordering::Acquire) && self.is_active()
    }
    pub(super) fn send_role_event(&self, frame: &[u8]) {
        let handshake = self.handshake.lock().unwrap();
        if handshake.0
            && self.role_events()
            && !crate::transport::send_lifetime_event(&self.lifetime, frame)
        {
            // A partial frame cannot be retried or followed by another event.
            // Closing only this lifetime withdraws its prompt and allows reassignment.
            let _ = self.lifetime.shutdown(std::net::Shutdown::Both);
        }
    }
    pub(crate) fn owner(&self) -> &crate::transport::ClientOwner {
        &self.owner
    }
    pub(crate) fn detached(&self) -> bool {
        self.detached.load(Ordering::Acquire)
    }
    pub(crate) fn handshake_complete(&self) {
        let mut handshake = self.handshake.lock().unwrap();
        handshake.0 = true;
        if let Some(reason) = handshake.1.take() {
            self.send_detach(&reason);
        }
    }
    fn invalidate(&self, session_closing: bool) {
        self.session_closing
            .store(session_closing, Ordering::Release);
        self.detached.store(true, Ordering::Release);
        self.active.store(false, Ordering::Release);
    }
    fn notify(&self, reason: &str) {
        let mut handshake = self.handshake.lock().unwrap();
        if handshake.0 {
            self.send_detach(reason);
        } else {
            handshake.1 = Some(reason.to_owned());
        }
    }
    fn send_detach(&self, reason: &str) {
        let event = ClientEvent {
            event: "client_detached".into(),
            reason: reason.into(),
        };
        let mut codec = bkpr_protocol::wire::Codec::new();
        if let Ok(bytes) = codec.encode_client_event(&event).and_then(|payload| {
            bkpr_protocol::wire::encode_frame(bkpr_protocol::wire::Kind::ClientEvent, payload)
        }) {
            crate::transport::send_lifetime_event(&self.lifetime, &bytes);
        }
        let _ = self.lifetime.shutdown(std::net::Shutdown::Both);
    }
}

impl Registry {
    /// Install the daemon-owned forwarding endpoint before any terminal starts.
    pub fn configure_agent_forwarding(&self, control_socket: &Path) -> Result<()> {
        {
            let state = self.inner.state.lock().unwrap();
            ensure!(
                state.live.is_empty() && state.spawning == 0 && !state.closing,
                "configure forwarding before first pane"
            );
        }
        let mut path = control_socket.as_os_str().to_owned();
        path.push(".agent");
        ensure!(
            path.as_os_str().as_encoded_bytes().len() < 104,
            "control path leaves insufficient room for its SSH-agent socket; select a shorter --socket path"
        );
        let relay = Arc::new(crate::ssh_agent::Relay::bind(Path::new(&path))?);
        let _transaction = self.inner.transaction.lock().unwrap();
        let state = self.inner.state.lock().unwrap();
        ensure!(
            state.live.is_empty() && state.spawning == 0 && !state.closing,
            "pane started during forwarding configuration"
        );
        drop(state);
        let clients = self.inner.clients.lock().unwrap();
        ensure!(
            clients.is_empty(),
            "configure forwarding before client registration"
        );
        let mut configured = self.inner.ssh_agent.lock().unwrap();
        ensure!(configured.is_none(), "agent forwarding already configured");
        *configured = Some(relay);
        Ok(())
    }

    fn agent_route_locked(
        &self,
        clients: &BTreeMap<String, Arc<ClientLease>>,
    ) -> Option<(u64, Option<crate::ssh_agent::Source>)> {
        let selected = clients
            .values()
            .filter_map(|client| Some((client, client.agent_socket.get()?.as_ref()?)))
            .filter(|(client, _)| {
                client.is_active()
                    && client.owner.is_alive()
                    && crate::transport::lifetime_connected(&client.lifetime)
            })
            .max_by_key(|(client, _)| client.activation_order.load(Ordering::Acquire));
        let identity = selected.map(|(client, _)| &client.id);
        let mut previous = self.inner.ssh_agent_selected.lock().unwrap();
        if previous.as_ref() == identity {
            return None;
        }
        *previous = identity.cloned();
        let sequence = self
            .inner
            .ssh_agent_sequence
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        let source = selected.map(|(client, path)| {
            let client = client.clone();
            crate::ssh_agent::Source {
                path: path.clone(),
                live: Arc::new(move || {
                    client.is_active()
                        && client.owner.is_alive()
                        && crate::transport::lifetime_connected(&client.lifetime)
                }),
            }
        });
        Some((sequence, source))
    }

    fn publish_agent_route(
        &self,
        route: Option<(u64, Option<crate::ssh_agent::Source>)>,
    ) -> Result<()> {
        let Some((sequence, source)) = route else {
            return Ok(());
        };
        let relay = self.inner.ssh_agent.lock().unwrap().clone();
        if let Some(relay) = relay {
            relay.select(sequence, source)?;
        }
        Ok(())
    }

    pub(crate) fn register_client(
        &self,
        stream: &UnixStream,
        session_id: &str,
        daemon_id: &str,
        session_instance_id: &str,
    ) -> Result<(Arc<ClientLease>, Value)> {
        ensure!(
            session_id == self.inner.session.session_id
                && daemon_id == self.inner.session.daemon_id
                && session_instance_id == self.inner.session.session_instance_id,
            NativeAuthorityFailure(
                bkpr_protocol::RequestAuthorityLoss::SessionIdentityMismatch,
                "session, daemon or session instance identity changed"
            )
        );
        let owner = crate::transport::ClientOwner::authenticate(stream)?;
        let client = Arc::new(ClientLease {
            id: Uuid::new_v4().to_string(),
            token: format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()),
            owner,
            lifetime: stream.try_clone()?,
            active: AtomicBool::new(false),
            activated: AtomicBool::new(false),
            detached: AtomicBool::new(false),
            session_closing: AtomicBool::new(false),
            handshake: Mutex::new((false, None)),
            agent_socket: std::sync::OnceLock::new(),
            activation_order: std::sync::atomic::AtomicU64::new(0),
            role_events: AtomicBool::new(false),
            widgets: AtomicBool::new(false),
            gui_selection: Mutex::new(None),
        });
        let mut clients = self.inner.clients.lock().unwrap();
        {
            let state = self.inner.state.lock().unwrap();
            healthy(&state)?;
            ensure!(
                !state.closing && !self.session_end_requested(),
                SessionClosing("daemon is shutting down")
            );
        }
        clients.insert(client.id.clone(), client.clone());
        let response = json!({"client":ClientAuthority {client_id:client.id.clone(),token:client.token.clone()},"session":self.inner.session});
        Ok((client, response))
    }
    /// Authenticate authority and OS peer, retaining the exact revocable client lease.
    pub(crate) fn client_lease(
        &self,
        authority: &ClientAuthority,
        operation: &Operation,
        stream: &UnixStream,
    ) -> Result<Arc<ClientLease>> {
        let clients = self.inner.clients.lock().unwrap();
        if !matches!(operation, Operation::SessionInfo) {
            self.request_admission()?;
        }
        let client = clients
            .get(&authority.client_id)
            .ok_or(NativeAuthorityFailure::retired(
                "unknown or detached client",
            ))?;
        ensure!(
            crate::harness::constant_equal(client.token.as_bytes(), authority.token.as_bytes()),
            "invalid client authority"
        );
        client.owner.validate(stream)?;
        ensure!(
            !client.detached(),
            NativeAuthorityFailure::retired("unknown or detached client")
        );
        if matches!(operation, Operation::SessionInfo) {
            ensure!(
                crate::transport::lifetime_connected(&client.lifetime),
                "client lifetime stream disconnected"
            );
        }
        Ok(client.clone())
    }

    /// Authenticates the active external client that sent a direct file opener.
    pub(crate) fn file_client(
        &self,
        authority: &ClientAuthority,
        operation: &Operation,
        stream: &UnixStream,
    ) -> Result<Arc<ClientLease>> {
        let client = self.client_lease(authority, operation, stream)?;
        Self::admit_user_client(&client)?;
        Ok(client)
    }

    fn admit_user_client(client: &ClientLease) -> Result<()> {
        client.ensure_active().map_err(|error| {
            if client.detached() && !error.is::<SessionClosing>() {
                NativeAuthorityFailure::retired("client attachment is inactive or detached").into()
            } else {
                error
            }
        })?;
        client.owner.ensure_external_to_daemon()
    }

    pub(crate) fn client_request(
        &self,
        authority: ClientAuthority,
        operation: Operation,
        stream: &UnixStream,
        reply_support: bkpr_protocol::wire::ReplySupport,
    ) -> Result<Payload> {
        let client = self.client_lease(&authority, &operation, stream)?;
        match operation {
            Operation::ClientActivate {
                detach_others,
                agent_socket,
                widgets,
            } => self
                .activate_client(&client, detach_others, agent_socket, widgets)
                .map(Payload::Control),
            Operation::ClientDetach => {
                self.detach_client(&client, "detached");
                Ok(Payload::Control(json!({"detached":true})))
            }
            Operation::Usage {
                after,
                wait_ms,
                curated,
            } => self.request_usage(after, wait_ms, curated, &|| {
                client.is_active()
                    && crate::transport::lifetime_connected(stream)
                    && crate::transport::lifetime_connected(&client.lifetime)
            }),
            Operation::Notifications { request } => self.request_notifications(request, &|| {
                client.is_active()
                    && crate::transport::lifetime_connected(stream)
                    && crate::transport::lifetime_connected(&client.lifetime)
            }),
            Operation::Channels { request } => {
                use bkpr_protocol::channels::{
                    ChannelRequest, ChannelResponse, ChannelSubscriptionStatus,
                };

                Self::admit_user_client(&client)?;
                let subscribe = matches!(&request, ChannelRequest::Subscribe { .. });
                let reply = self.request_channels(request, &|| {
                    client.channel_connected(|| crate::transport::lifetime_connected(stream))
                })?;
                if reply_support.authority_failure
                    && subscribe
                    && client.detached()
                    && matches!(
                        &reply,
                        Payload::Channels(ChannelResponse::Changes {
                            status: ChannelSubscriptionStatus::Closed,
                            ..
                        })
                    )
                {
                    // Subscribe also returns Closed when its cancellation predicate
                    // fires. A retired lease says nothing about the channel itself.
                    return Err(NativeAuthorityFailure::retired(
                        "client attachment retired during channel subscription",
                    )
                    .into());
                }
                Ok(reply)
            }
            Operation::Roles { request } => {
                Self::admit_user_client(&client)?;
                self.request_roles(&client, request, &|| {
                    client.channel_connected(|| crate::transport::lifetime_connected(stream))
                })
            }
            operation if requires_external_user(&operation) => {
                Self::admit_user_client(&client)?;
                self.request_for_client(
                    Request::new(operation),
                    Some(client),
                    reply_support,
                    chat::Author::Unverified,
                )
            }
            Operation::Client { .. }
            | Operation::ClientRegister { .. }
            | Operation::Shutdown
            | Operation::DaemonInfo
            | Operation::SessionOpen { .. }
            | Operation::PaneGuiLaunch { .. }
            | Operation::DaemonShutdown { .. }
            | Operation::HarnessBegin { .. }
            | Operation::HarnessEvent { .. }
            | Operation::HarnessContext { .. }
            | Operation::Agent { .. } => {
                bail!("operation is not available through a managed client")
            }
            operation => {
                let author = self.chat_author(&operation, || Self::admit_user_client(&client))?;
                self.request_for_client(
                    Request::new(operation),
                    Some(client),
                    reply_support,
                    author,
                )
            }
        }
    }
    /// Whether an attached frontend says it can show chat widgets. Others may not.
    pub(super) fn shows_widgets(&self) -> bool {
        let clients = self.inner.clients.lock().unwrap();
        clients
            .values()
            .any(|client| client.widgets.load(Ordering::Acquire) && client.role_connected())
    }
    fn activate_client(
        &self,
        client: &Arc<ClientLease>,
        detach_others: bool,
        agent_socket: Option<PathBuf>,
        widgets: bool,
    ) -> Result<Value> {
        if let Some(path) = &agent_socket {
            ensure!(
                path.is_absolute(),
                "agent socket must be an absolute native path"
            );
        }
        let (retired, route) = {
            let mut clients = self.inner.clients.lock().unwrap();
            {
                let state = self.inner.state.lock().unwrap();
                healthy(&state)?;
                ensure!(
                    !state.closing && !self.session_end_requested(),
                    SessionClosing("daemon is shutting down")
                );
            }
            ensure!(
                clients
                    .get(&client.id)
                    .is_some_and(|current| Arc::ptr_eq(current, client))
                    && !client.detached(),
                NativeAuthorityFailure::retired("client attachment ended before activation")
            );
            ensure!(
                client.owner.is_alive(),
                "client attachment ended before activation"
            );
            ensure!(
                crate::transport::lifetime_connected(&client.lifetime),
                "client lifetime stream disconnected before activation"
            );
            client.widgets.store(widgets, Ordering::Release);
            if client.activated.swap(true, Ordering::AcqRel) {
                return Ok(json!({"activated":true,"already_active":true}));
            }
            client
                .agent_socket
                .set(agent_socket)
                .map_err(|_| anyhow::anyhow!("agent source already published"))?;
            client.activation_order.store(
                self.inner
                    .ssh_agent_sequence
                    .load(Ordering::Acquire)
                    .saturating_add(1),
                Ordering::Release,
            );
            client.active.store(true, Ordering::Release);
            let retired = if detach_others {
                let retired = clients
                    .values()
                    .filter(|other| !Arc::ptr_eq(other, client))
                    .cloned()
                    .collect::<Vec<_>>();
                for other in &retired {
                    other.invalidate(false);
                    clients.remove(&other.id);
                }
                retired
            } else {
                Vec::new()
            };
            let route = self.agent_route_locked(&clients);
            (retired, route)
        };
        let forwarding = self.publish_agent_route(route);
        for other in retired {
            self.finish_client_detach(&other, "takeover");
        }
        forwarding
            .context("client activated but agent routing failed; do not replay activation")?;
        Ok(json!({"activated":true,"already_active":false}))
    }
    pub(crate) fn detach_client(&self, client: &Arc<ClientLease>, reason: &str) {
        let (removed, route) = {
            let mut clients = self.inner.clients.lock().unwrap();
            if !clients
                .get(&client.id)
                .is_some_and(|current| Arc::ptr_eq(current, client))
            {
                return;
            }
            client.invalidate(reason == "shutdown");
            let removed = clients.remove(&client.id);
            let route = self.agent_route_locked(&clients);
            (removed, route)
        };
        let _ = self.publish_agent_route(route);
        if removed.is_some() {
            self.finish_client_detach(client, reason);
        }
    }
    pub(super) fn detach_all_clients(&self, reason: &str) {
        let (clients, route) = {
            let mut clients = self.inner.clients.lock().unwrap();
            for client in clients.values() {
                client.invalidate(reason == "shutdown");
            }
            let retired = std::mem::take(&mut *clients);
            let route = self.agent_route_locked(&clients);
            (retired, route)
        };
        let _ = self.publish_agent_route(route);
        for client in clients.values() {
            self.finish_client_detach(client, reason);
        }
    }
    fn finish_client_detach(&self, client: &Arc<ClientLease>, reason: &str) {
        self.role_client_detached(&client.id);
        client.notify(reason);
        let panes = self
            .inner
            .state
            .lock()
            .unwrap()
            .live
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for pane in panes {
            pane.detach_client_views(client);
        }
    }
}

#[cfg(test)]
impl Registry {
    pub(super) fn test_role_client(&self) -> (Arc<ClientLease>, UnixStream) {
        let (client, server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let session = &self.inner.session;
        let (lease, _) = self
            .register_client(
                &server,
                &session.session_id,
                &session.daemon_id,
                &session.session_instance_id,
            )
            .unwrap();
        lease.handshake_complete();
        self.activate_client(&lease, false, None, false).unwrap();
        (lease, client)
    }
}

#[cfg(test)]
mod tests;
