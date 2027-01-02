//! Durable session-local channels. The transport supplies each caller's authority.

use anyhow::{Result, ensure};
use bkpr_protocol::channels::{
    AttachmentMediaType, AttachmentUpload, ChannelCursor, ChannelId, ChannelMentionBinding,
    ChannelRequest, ChannelResponse, ChannelSubscriptionStatus, Participant, ParticipantId,
};
use bkpr_protocol::roles::RoleGrant;
use bkpr_protocol::{ChannelNotificationSource, SessionInfo};
use std::{
    collections::{BTreeSet, VecDeque},
    io::Cursor,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

pub(crate) use store::catalog::CatalogRead;
pub use store::files::{FileAccess, FileUpload, FileUploadStart, FileUploadStatus};
mod artifacts;
mod store;
#[cfg(test)]
mod tests;
mod thumbnail;

const MAX_REQUESTS: usize = 16;
const MAX_SUBSCRIBERS: usize = 16;
const CANCEL_CHECK: Duration = Duration::from_millis(100);
/// Bounded fair permit wait for ordinary requests and subscriptions.
const PERMIT_WAIT: Duration = Duration::from_secs(5);
/// Ordinary durable store acquisition bound.
const STORE_WAIT: Duration = Duration::from_secs(1);
/// Longer durable store bound for native wake and notification paths.
const WAKE_STORE_WAIT: Duration = Duration::from_secs(5);
const STOP_STORE_WAIT: Duration = Duration::from_secs(5);
pub(crate) const STALE_USER_MENTION: &str = "selected channel mention changed or left the channel; refresh the roster and select it again; nothing was posted";

/// Current workspace participant supplied by the authenticated owner, not the request.
#[derive(Clone)]
pub struct WorkspaceParticipant {
    /// Stable reference and current safe display label.
    pub actor: Participant,
    /// Exact live launch eligible for wake work, if any; never restored from channel storage.
    pub launch_id: Option<String>,
    /// Native binding revision of the launch at roster admission.
    pub binding_revision: u64,
    /// Model observed on the live binding, never a routing selector.
    pub model: Option<Arc<bkpr_protocol::HarnessModel>>,
}

/// Authority and routing snapshot for the workspace resolved by the channel engine.
pub struct ChannelAuthority {
    /// Authenticated caller, including its stable participant ID.
    pub actor: Participant,
    /// Exact authenticated agent launch; absent for the session user.
    pub launch_id: Option<String>,
    /// Harness attested by that same launch, never supplied by a channel request.
    pub author_harness: Option<bkpr_protocol::HarnessKind>,
    /// Model observed on the authenticated author's binding at admission.
    pub author_model: Option<Arc<bkpr_protocol::HarnessModel>>,
    /// Whether this caller may mutate state through the current attachment.
    pub writable: bool,
    /// Whether this exact workspace is still active; only the user can inspect an archive.
    pub workspace_open: bool,
    /// Authoritative workspace display name when the workspace exists.
    pub workspace_name: Option<String>,
    /// Currently authorized workspace participants, in addition to the caller.
    pub participants: Vec<WorkspaceParticipant>,
}

/// Verified loss of channel access or of the requesting attachment/session.
///
/// Admission adapters must not use this for internal, storage or registry health failures.
#[derive(Debug)]
pub(crate) struct ChannelAccessLost;

impl std::fmt::Display for ChannelAccessLost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("channel unavailable")
    }
}

impl std::error::Error for ChannelAccessLost {}

pub(crate) struct WakeTarget<'a> {
    pub(crate) launch: &'a str,
    pub(crate) binding: u64,
    participant: &'a str,
    addressed: bool,
}

impl<'a> WakeTarget<'a> {
    /// Address one live agent, if it has a launch to wake.
    fn addressed(entry: &'a WorkspaceParticipant) -> Option<Self> {
        Some(Self {
            launch: entry.launch_id.as_deref()?,
            binding: entry.binding_revision,
            participant: entry.actor.id.as_ref(),
            addressed: true,
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ChannelRecipient<'a> {
    pub(crate) launch: &'a str,
    pub(crate) binding: u64,
    pub(crate) participant: &'a str,
}

pub(crate) struct ChannelClaim<'a> {
    pub(crate) recipient: ChannelRecipient<'a>,
    pub(crate) batch_id: &'a str,
    pub(crate) receiver_id: &'a str,
    pub(crate) generation: u64,
    pub(crate) deadline: u64,
}

/// Authority callbacks for a recipient-scoped wake lookup.
pub(crate) struct ChannelWakeAccess<'a> {
    pub(crate) admit: &'a dyn Fn(&str) -> Result<ChannelAuthority>,
    pub(crate) author_mention: &'a dyn Fn(&str, &ParticipantId) -> Result<Option<String>>,
    pub(crate) connected: &'a dyn Fn() -> bool,
}

/// Format the opaque handle accepted by the exact live-agent mention resolver.
pub(crate) fn agent_mention_id(launch: &str, binding: u64) -> String {
    format!("{launch}:{binding}")
}

pub(crate) struct ChannelRoutes<'a> {
    pub(crate) workspace: Option<&'a str>,
    pub(crate) exact_mentions: Option<(&'a str, u64)>,
    pub(crate) publish: &'a dyn Fn(&[WakeTarget<'_>]),
    pub(crate) binding_live: &'a dyn Fn(&str, u64) -> bool,
    pub(crate) direct_peer: &'a dyn Fn(&ParticipantId) -> Result<Option<WorkspaceParticipant>>,
    pub(crate) fence_user_mentions: &'a UserMentionFence<'a>,
}

/// Backend-derived event, before a workspace assigns it a post.
#[derive(Clone, Debug)]
pub(crate) struct NewEvent {
    pub(crate) kind: &'static str,
    /// Stable identity of the observed fact, at most one post per workspace.
    pub(crate) id: String,
    pub(crate) url: Option<String>,
    /// Readable Markdown body, with provider text already escaped.
    pub(crate) text: String,
}

/// Outcome of recording a batch of backend events.
#[derive(Debug, Default)]
pub(crate) struct PublishedEvents {
    pub(crate) posts: usize,
    /// Indexes of events left unrecorded because their wakes didn't fit or the workspace
    /// is closing. Closing can fail and leave the workspace open.
    pub(crate) deferred: Vec<usize>,
    /// Indexes of recorded events with at least one durable wake, including events that
    /// an earlier attempt had already recorded.
    pub(crate) woken: Vec<usize>,
}

/// Admits a commit, given whether an agent's selection counts for an event by its index.
pub(crate) type AdmitEvents<'a> =
    dyn Fn(&dyn Fn(usize, &Participant) -> bool) -> Result<MutexGuard<'a, ()>> + 'a;

/// Live context for committing backend events to one workspace.
pub(crate) struct EventRoutes<'a> {
    /// Agents verified for each event at these indexes, in the same order. Resolved as one
    /// batch while bindings are fenced, with the workspace's current Coordinator, if any.
    pub(crate) recipients: &'a EventRecipients<'a>,
    pub(crate) binding_live: &'a dyn Fn(&str, u64) -> bool,
    pub(crate) fence: &'a UserMentionFence<'a>,
    /// Final admission, taken after every write and held through commit and wake
    /// publication. An error records nothing.
    pub(crate) commit: &'a AdmitEvents<'a>,
    pub(crate) publish: &'a dyn Fn(&[WakeTarget<'_>]),
}

pub(crate) type EventRecipients<'a> =
    dyn Fn(&[usize], Option<&RoleGrant>) -> Result<Vec<Vec<WorkspaceParticipant>>> + 'a;

pub(crate) type UserMentionFence<'a> =
    dyn Fn(&str, &[ChannelMentionBinding]) -> Result<MutexGuard<'a, ()>> + 'a;

/// Roster required by the exact channel resolved under the store writer.
#[derive(Clone, Copy)]
pub(crate) enum RosterScope<'a> {
    /// Use the request's usual workspace roster policy.
    Workspace,
    /// Include the session user but do not collect agent recipients.
    WithoutAgents,
    /// Include the session user and only this live, bound launch, if any.
    Tenure(&'a str),
    /// Include the session user and only this live, bound participant, if any.
    Participant(&'a ParticipantId),
}

/// Channel storage and bounded subscription admission for one exclusively leased session.
pub struct ChannelEngine {
    root: Arc<Path>,
    session_id: String,
    file_cleanup: Mutex<()>,
    uploads: Arc<Mutex<store::files::ActiveUploads>>,
    store: Mutex<StoreSlot>,
    store_ready: Condvar,
    retirement_epoch: AtomicU64,
    launch_active: Arc<std::sync::OnceLock<Box<LaunchActive>>>,
    catalog_epoch: AtomicU64,
    requests: AdmissionGate,
    subscriptions: AdmissionGate,
    generation: Mutex<u64>,
    changed: Condvar,
    attention_origin: Option<String>,
    attention_wake: std::sync::OnceLock<AttentionWaker>,
}

/// Bounded per-root wake hints; overflow requests a scan of the durable outboxes.
#[derive(Clone)]
pub(crate) struct AttentionWaker {
    pub(crate) roots: crossbeam_channel::Sender<Arc<Path>>,
    pub(crate) overflow: crossbeam_channel::Sender<()>,
}

impl AttentionWaker {
    fn signal(&self, root: &Arc<Path>) {
        if let Err(crossbeam_channel::TrySendError::Full(_)) = self.roots.try_send(root.clone()) {
            let _ = self.overflow.try_send(());
        }
    }
}

type LaunchActive = dyn Fn(&str) -> bool + Send + Sync;

enum StoreSlot {
    Idle(Option<store::Store>),
    Busy,
}

struct StoreGuard<'a> {
    engine: &'a ChannelEngine,
    store: Option<store::Store>,
}

impl Drop for StoreGuard<'_> {
    fn drop(&mut self) {
        *self.engine.store.lock().unwrap() = StoreSlot::Idle(self.store.take());
        self.engine.store_ready.notify_one();
    }
}

struct AdmissionGate {
    limit: usize,
    state: Mutex<AdmissionState>,
    ready: Condvar,
}

#[derive(Default)]
struct AdmissionState {
    active: usize,
    next_ticket: u64,
    queue: VecDeque<u64>,
}

struct AdmissionPermit<'a> {
    gate: &'a AdmissionGate,
}

impl AdmissionGate {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            state: Mutex::new(AdmissionState::default()),
            ready: Condvar::new(),
        }
    }

    fn acquire<'a>(
        &'a self,
        deadline: Instant,
        cancelled: &impl Fn() -> bool,
    ) -> Result<AdmissionPermit<'a>> {
        self.acquire_inner(deadline, false, cancelled)
    }

    fn acquire_immediate<'a>(
        &'a self,
        cancelled: &impl Fn() -> bool,
    ) -> Result<AdmissionPermit<'a>> {
        self.acquire_inner(Instant::now(), true, cancelled)
    }

    fn acquire_inner<'a>(
        &'a self,
        deadline: Instant,
        immediate: bool,
        cancelled: &impl Fn() -> bool,
    ) -> Result<AdmissionPermit<'a>> {
        if cancelled() {
            return Err(anyhow::anyhow!("channel request cancelled"));
        }
        let mut state = self.state.lock().unwrap();
        if immediate {
            if state.queue.is_empty() && state.active < self.limit {
                state.active += 1;
                return Ok(AdmissionPermit { gate: self });
            }
            return Err(anyhow::Error::new(ChannelAdmission::Capacity));
        }
        if deadline <= Instant::now() {
            return Err(anyhow::Error::new(ChannelAdmission::Capacity));
        }
        if state.queue.is_empty() && state.active < self.limit {
            state.active += 1;
            return Ok(AdmissionPermit { gate: self });
        }
        let ticket = state.next_ticket;
        state.next_ticket = state.next_ticket.wrapping_add(1);
        state.queue.push_back(ticket);
        loop {
            if cancelled() {
                let front = Self::remove_waiter(&mut state, ticket);
                if front && state.active < self.limit && !state.queue.is_empty() {
                    self.ready.notify_all();
                }
                return Err(anyhow::anyhow!("channel request cancelled"));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let front = Self::remove_waiter(&mut state, ticket);
                if front && state.active < self.limit && !state.queue.is_empty() {
                    self.ready.notify_all();
                }
                return Err(anyhow::Error::new(ChannelAdmission::Capacity));
            }
            if state.queue.front() == Some(&ticket) && state.active < self.limit {
                state.queue.pop_front();
                state.active += 1;
                if state.active < self.limit && !state.queue.is_empty() {
                    self.ready.notify_all();
                }
                return Ok(AdmissionPermit { gate: self });
            }
            state = self
                .ready
                .wait_timeout(state, remaining.min(CANCEL_CHECK))
                .unwrap()
                .0;
        }
    }

    fn remove_waiter(state: &mut AdmissionState, ticket: u64) -> bool {
        if let Some(index) = state.queue.iter().position(|queued| *queued == ticket) {
            state.queue.remove(index);
            index == 0
        } else {
            false
        }
    }

    #[cfg(test)]
    fn hold_for_test(&self, count: usize) -> Vec<AdmissionPermit<'_>> {
        assert!(count <= self.limit);
        let state = self.state.lock().unwrap();
        let (mut state, _) = self
            .ready
            .wait_timeout_while(state, PERMIT_WAIT, |state| {
                state.active != 0 || !state.queue.is_empty()
            })
            .unwrap();
        assert_eq!(
            state.active, 0,
            "could not isolate ordinary channel permits"
        );
        assert!(
            state.queue.is_empty(),
            "ordinary channel requests are still queued"
        );
        state.active = count;
        (0..count).map(|_| AdmissionPermit { gate: self }).collect()
    }

    #[cfg(test)]
    fn waiting(&self) -> usize {
        self.state.lock().unwrap().queue.len()
    }

    #[cfg(test)]
    fn active(&self) -> usize {
        self.state.lock().unwrap().active
    }
}

impl Drop for AdmissionPermit<'_> {
    fn drop(&mut self) {
        let mut state = self.gate.state.lock().unwrap();
        assert!(state.active > 0);
        state.active -= 1;
        self.gate.ready.notify_all();
    }
}

struct Subscription {
    channel_id: ChannelId,
    after: Option<ChannelCursor>,
    limit: u16,
    deadline: Instant,
    supports_questions: bool,
}

impl ChannelEngine {
    #[cfg(test)]
    fn new(root: PathBuf) -> Self {
        Self::with_identity(root, "fixture-session".into())
    }

    fn with_identity(root: PathBuf, session_id: String) -> Self {
        Self {
            root: root.into(),
            session_id,
            file_cleanup: Mutex::new(()),
            uploads: Arc::default(),
            store: Mutex::new(StoreSlot::Idle(None)),
            store_ready: Condvar::new(),
            retirement_epoch: AtomicU64::new(0),
            launch_active: Arc::new(std::sync::OnceLock::new()),
            catalog_epoch: AtomicU64::new(0),
            requests: AdmissionGate::new(MAX_REQUESTS),
            subscriptions: AdmissionGate::new(MAX_SUBSCRIBERS),
            generation: Mutex::new(0),
            changed: Condvar::new(),
            attention_origin: None,
            attention_wake: std::sync::OnceLock::new(),
        }
    }

    /// Construct a lazy engine beneath the private, exclusively leased root of the identified session.
    pub fn for_session(root: PathBuf, session: &SessionInfo) -> Self {
        let mut engine = Self::with_identity(root, session.session_id.clone());
        engine.attention_origin = Some(
            serde_json::to_string(&attention_session(session))
                .expect("typed attention origin serialization is infallible"),
        );
        engine
    }

    /// Provision committed workspaces without making their lifecycle depend on channel
    /// storage. List and Create retry missed provisioning and surface storage errors.
    pub(crate) fn provision<'a>(&self, workspaces: impl IntoIterator<Item = &'a str>) {
        let result = self
            .acquire_store(Instant::now() + STORE_WAIT, &|| false)
            .map_err(StoreAdmission::into_error)
            .and_then(|mut writer| writer.store.as_mut().unwrap().provision(workspaces));
        if result.is_err() {
            crate::diagnostics::record("channels.provision", None, "deferred");
        }
    }

    pub(crate) fn maintain_legacy(
        &self,
        now_ms: u64,
        workspace_for_pane: impl Fn(&str) -> Option<String>,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<u64>> {
        let mut writer = self
            .acquire_store(Instant::now() + STORE_WAIT, &cancelled)
            .map_err(StoreAdmission::into_error)?;
        writer
            .store
            .as_mut()
            .unwrap()
            .maintain_legacy(&self.root, now_ms, &workspace_for_pane)
    }

    /// Execute one typed operation, checking authority against the resolved workspace.
    ///
    /// `admit` must sample live authority without blocking on I/O or returning a registry
    /// guard. Only a typed access loss closes a subscription in response to an admission
    /// error; other errors propagate. `workspace_open` reads exact committed workspace
    /// presence independently of the caller or a provisional close reservation. The caller
    /// must not hold a registry lock around this call. `cancelled` stops pending waits but
    /// does not roll back admitted mutations.
    #[cfg(test)]
    pub fn request(
        &self,
        request: ChannelRequest,
        admit: impl Fn(&str) -> Result<ChannelAuthority>,
        workspace_open: impl Fn(&str) -> bool,
        cancelled: impl Fn() -> bool,
    ) -> Result<ChannelResponse> {
        let fence = Mutex::new(());
        self.request_routed(
            request,
            |workspace, _| admit(workspace),
            workspace_open,
            cancelled,
            ChannelRoutes {
                workspace: None,
                exact_mentions: None,
                publish: &|_| {},
                binding_live: &|_, _| true,
                direct_peer: &|_| Ok(None),
                fence_user_mentions: &|_, _| Ok(fence.lock().unwrap()),
            },
        )
        .map(|(response, _)| response)
    }

    pub(crate) fn request_routed(
        &self,
        request: ChannelRequest,
        admit: impl Fn(&str, RosterScope<'_>) -> Result<ChannelAuthority>,
        workspace_open: impl Fn(&str) -> bool,
        cancelled: impl Fn() -> bool,
        routes: ChannelRoutes<'_>,
    ) -> Result<(ChannelResponse, bool)> {
        request.validate()?;
        if let ChannelRequest::Subscribe {
            channel_id,
            after,
            limit,
            wait_ms,
            supports_questions,
        } = request
        {
            let started = Instant::now();
            let deadline = started + Duration::from_millis(u64::from(wait_ms));
            let _permit = if wait_ms == 0 {
                self.subscriptions.acquire_immediate(&cancelled)?
            } else {
                self.subscriptions
                    .acquire(deadline.min(started + PERMIT_WAIT), &cancelled)?
            };
            return self
                .subscribe(
                    Subscription {
                        channel_id,
                        after,
                        limit,
                        deadline,
                        supports_questions,
                    },
                    |workspace| admit(workspace, RosterScope::Workspace),
                    workspace_open,
                    cancelled,
                    routes.workspace,
                )
                .map(|response| (response, false));
        }
        let _permit = self
            .requests
            .acquire(Instant::now() + PERMIT_WAIT, &cancelled)?;
        if let ChannelRequest::ResolveAttachment {
            channel_id,
            attachment_id,
        } = &request
        {
            let (attachment, _) = self.resolve_routed(
                channel_id,
                attachment_id,
                routes.workspace,
                &|ws| admit(ws, RosterScope::Workspace),
                &cancelled,
                |authority| {
                    Ok(
                        store::files::file_principal(authority, routes.exact_mentions)?
                            .into_owned(),
                    )
                },
            )?;
            return Ok((ChannelResponse::AttachmentResolved { attachment }, false));
        }
        let with_store_admission = |deadline| {
            self.acquire_store(deadline, &cancelled)
                .map_err(StoreAdmission::into_admission_error)
        };
        let with_store_untyped = |deadline| {
            self.acquire_store(deadline, &cancelled)
                .map_err(StoreAdmission::into_error)
        };
        if let ChannelRequest::GetAttachmentThumbnail {
            channel_id,
            attachment_id,
        } = request
        {
            let work = thumbnail::Work::admit()?;
            let deadline = work.deadline();
            let admit = |workspace: &str| admit(workspace, RosterScope::Workspace);
            let input = with_store_admission(deadline.min(Instant::now() + STORE_WAIT))?.run(
                &workspace_open,
                |store| {
                    store.thumbnail_source(
                        &channel_id,
                        &attachment_id,
                        &admit,
                        routes.workspace,
                        routes.exact_mentions,
                    )
                },
            )?;
            let bytes = if let Some(input) = input {
                let legacy = matches!(input, thumbnail::Input::Legacy(_));
                let bytes = work.render(input)?;
                // Recheck read and staging authority before publishing either outcome.
                with_store_untyped(deadline.min(Instant::now() + STORE_WAIT))?.run(
                    &workspace_open,
                    |store| {
                        store.recheck_thumbnail(
                            &channel_id,
                            &attachment_id,
                            &admit,
                            routes.workspace,
                            routes.exact_mentions,
                            legacy,
                        )
                    },
                )?;
                ensure!(
                    Instant::now() < deadline,
                    "channel thumbnail deadline expired"
                );
                bytes
            } else {
                None
            };
            return Ok((
                ChannelResponse::AttachmentThumbnail {
                    attachment_id,
                    bytes,
                },
                false,
            ));
        }
        let upload = matches!(&request, ChannelRequest::UploadAttachment { .. });
        if let ChannelRequest::UploadAttachment { channel_id, upload } = &request {
            let mut writer = with_store_admission(Instant::now() + STORE_WAIT)?;
            writer.run(&workspace_open, |store| {
                store.authorize_upload(
                    channel_id,
                    &|workspace| admit(workspace, RosterScope::Workspace),
                    routes.workspace,
                )
            })?;
            drop(writer);
            validate_image(upload)?;
            self.clean_files(&cancelled)?;
        }
        let mut writer = if upload {
            with_store_untyped(Instant::now() + STORE_WAIT)?
        } else {
            with_store_admission(Instant::now() + STORE_WAIT)?
        };
        writer.run(&workspace_open, |store| {
            let (response, changed) = store.request(
                request,
                admit,
                routes,
                self.attention_origin.as_deref(),
                |store, workspace| {
                    self.flush_retirements(store, &workspace_open)?;
                    Ok(!workspace_open(workspace))
                },
            )?;
            if changed {
                self.publish_change(&response);
            }
            Ok((response, changed))
        })
    }

    /// Post directly to an exact launch, publishing a new post like an ordinary one.
    pub(crate) fn post_direct(
        &self,
        cancelled: &impl Fn() -> bool,
        workspace_open: &impl Fn(&str) -> bool,
        post: impl FnOnce(&mut store::Store, Option<&str>) -> Result<(ChannelResponse, bool)>,
    ) -> Result<ChannelResponse> {
        self.with_delivery_store(cancelled, workspace_open, |store| {
            let (response, changed) = post(store, self.attention_origin.as_deref())?;
            if changed {
                self.publish_change(&response);
            }
            Ok(response)
        })
    }

    /// Announce a committed change, waking the host worker if it requests user attention.
    fn publish_change(&self, response: &ChannelResponse) {
        self.invalidate();
        if matches!(
            response,
            ChannelResponse::Posted {
                attention: true,
                ..
            }
        ) && let Some(wake) = self.attention_wake.get()
        {
            wake.signal(&self.root);
        }
    }

    /// Commit backend events and their wakes off every registry lock. Success means the
    /// events are durable or were already recorded, not that any agent received them.
    /// A workspace that no longer exists drops them.
    pub(crate) fn publish_events(
        &self,
        workspace: &str,
        events: &[&NewEvent],
        cancelled: &impl Fn() -> bool,
        workspace_open: &impl Fn(&str) -> bool,
        routes: &EventRoutes<'_>,
    ) -> Result<PublishedEvents> {
        let published = self.with_wake_delivery_store(cancelled, workspace_open, |store| {
            if workspace_open(workspace) {
                store.publish_events(workspace, events, routes)
            } else {
                Ok(PublishedEvents::default())
            }
        })?;
        if published.posts != 0 {
            self.invalidate();
        }
        Ok(published)
    }

    pub(crate) fn with_delivery_store<T>(
        &self,
        cancelled: &impl Fn() -> bool,
        workspace_open: &impl Fn(&str) -> bool,
        work: impl FnOnce(&mut store::Store) -> Result<T>,
    ) -> Result<T> {
        self.with_store_request(cancelled, STORE_WAIT, |writer| {
            writer.run(workspace_open, work)
        })
    }

    /// Native wake and notification operations wait longer for the single writer.
    pub(crate) fn with_wake_delivery_store<T>(
        &self,
        cancelled: &impl Fn() -> bool,
        workspace_open: &impl Fn(&str) -> bool,
        work: impl FnOnce(&mut store::Store) -> Result<T>,
    ) -> Result<T> {
        self.with_store_request(cancelled, WAKE_STORE_WAIT, |writer| {
            writer.run(workspace_open, work)
        })
    }

    /// Share post/tenure serialization without making volatile revocation
    /// depend on unrelated durable wake reconciliation.
    pub(crate) fn with_channel_store<T>(
        &self,
        cancelled: &impl Fn() -> bool,
        work: impl FnOnce(&mut store::Store) -> Result<T>,
    ) -> Result<T> {
        self.with_store_request(cancelled, STORE_WAIT, |writer| {
            work(writer.store.as_mut().unwrap())
        })
    }

    pub(crate) fn try_channel_store<T>(
        &self,
        cancelled: &impl Fn() -> bool,
        work: impl FnOnce(&mut store::Store) -> T,
    ) -> Result<Option<T>> {
        let _permit = match self.requests.acquire_immediate(cancelled) {
            Ok(permit) => permit,
            Err(_) if cancelled() => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut writer = match self.acquire_store(Instant::now(), cancelled) {
            Ok(writer) => writer,
            Err(StoreAdmission::Cancelled) => return Ok(None),
            Err(error) => return Err(error.into_admission_error()),
        };
        Ok(Some(work(writer.store.as_mut().unwrap())))
    }

    /// After closing admission, wait for the already admitted writer without
    /// queueing behind ordinary requests or opening a store that has no live roles.
    pub(crate) fn with_stopping_store<T>(
        &self,
        work: impl FnOnce(Option<&store::Store>) -> Result<T>,
    ) -> Result<T> {
        let writer = self
            .checkout_store(Instant::now() + STOP_STORE_WAIT, &|| false)
            .map_err(StoreAdmission::into_error)
            .map_err(|error| {
                error.context("could not checkpoint Coordinator during orderly stop")
            })?;
        work(writer.store.as_ref())
    }

    fn with_store_request<T>(
        &self,
        cancelled: &impl Fn() -> bool,
        store_wait: Duration,
        work: impl FnOnce(&mut StoreGuard<'_>) -> Result<T>,
    ) -> Result<T> {
        let _permit = self
            .requests
            .acquire(Instant::now() + PERMIT_WAIT, cancelled)?;
        self.with_available_store_admission(Instant::now() + store_wait, cancelled, work)
    }

    fn with_available_store<T>(
        &self,
        deadline: Instant,
        cancelled: &dyn Fn() -> bool,
        work: impl FnOnce(&mut StoreGuard<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut writer = self
            .acquire_store(deadline, &cancelled)
            .map_err(StoreAdmission::into_error)?;
        work(&mut writer)
    }

    fn with_available_store_admission<T>(
        &self,
        deadline: Instant,
        cancelled: &dyn Fn() -> bool,
        work: impl FnOnce(&mut StoreGuard<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut writer = self
            .acquire_store(deadline, &cancelled)
            .map_err(StoreAdmission::into_admission_error)?;
        work(&mut writer)
    }

    /// Simulates already admitted ordinary requests without holding the store.
    #[cfg(test)]
    pub(crate) fn with_request_capacity_exhausted<T>(&self, work: impl FnOnce() -> T) -> T {
        let _permits = self.requests.hold_for_test(MAX_REQUESTS);
        work()
    }

    #[cfg(test)]
    pub(crate) fn request_waiting(&self) -> usize {
        self.requests.waiting()
    }

    #[cfg(test)]
    pub(crate) fn request_active(&self) -> usize {
        self.requests.active()
    }

    /// Bounded FIFO permit admission and bounded unordered store acquisition for wake
    /// claims; work runs only after both slots are held. Admission expiry defers to the
    /// subscription waiter instead of ending its stream.
    pub(crate) fn with_wake_claim_store<T>(
        &self,
        deadline: Instant,
        immediate: bool,
        cancelled: &impl Fn() -> bool,
        workspace_open: &impl Fn(&str) -> bool,
        work: impl FnOnce(&mut store::Store) -> Result<T>,
    ) -> Result<Option<T>> {
        let started = Instant::now();
        let _permit = match if immediate {
            self.requests.acquire_immediate(cancelled)
        } else {
            self.requests
                .acquire(deadline.min(started + PERMIT_WAIT), cancelled)
        } {
            Ok(permit) => permit,
            Err(error) if error.is::<ChannelAdmission>() => return Ok(None),
            Err(error) => return Err(error),
        };
        if !immediate && Instant::now() >= deadline {
            return Ok(None);
        }
        let mut writer =
            match self.acquire_store(deadline.min(Instant::now() + WAKE_STORE_WAIT), cancelled) {
                Ok(writer) => writer,
                Err(StoreAdmission::Busy) => return Ok(None),
                Err(error) => return Err(error.into_error()),
            };
        if !immediate && Instant::now() >= deadline {
            return Ok(None);
        }
        writer.run(workspace_open, work).map(Some)
    }

    pub(crate) fn set_attention_waker(&self, wake: AttentionWaker) {
        assert!(self.attention_wake.set(wake).is_ok());
        self.attention_wake.get().unwrap().signal(&self.root);
    }

    /// Wake waiters to recheck authority after workspace, attachment or session invalidation.
    /// This never opens storage or acquires the channel writer.
    pub fn invalidate(&self) {
        let mut generation = self.generation.lock().unwrap();
        *generation = generation.wrapping_add(1);
        self.changed.notify_all();
    }

    pub(crate) fn workspace_added(&self) {
        self.catalog_epoch.fetch_add(1, Ordering::Release);
        self.invalidate();
    }

    /// Queue retirement after durable workspace closure and wake subscriptions.
    /// The next store operation reconciles pending work against committed workspace presence.
    /// Opening the store retires all work from a previous runtime. This never takes the writer.
    pub fn retire_workspace(&self) {
        self.catalog_epoch.fetch_add(1, Ordering::Release);
        self.reconcile_retired_work();
    }

    /// Mark pending work for reconciliation on the next writer turn, without taking the writer.
    pub(crate) fn reconcile_retired_work(&self) {
        self.retirement_epoch.fetch_add(1, Ordering::Release);
        self.invalidate();
    }

    pub(crate) fn set_launch_liveness(
        &self,
        active: impl Fn(&str) -> bool + Send + Sync + 'static,
    ) {
        assert!(self.launch_active.set(Box::new(active)).is_ok());
    }

    fn flush_retirements(
        &self,
        store: &mut store::Store,
        workspace_open: &impl Fn(&str) -> bool,
    ) -> Result<()> {
        let epoch = self.retirement_epoch.load(Ordering::Acquire);
        if store.retirement_epoch != epoch {
            store.retire_closed_workspaces(workspace_open)?;
            if let Some(active) = self.launch_active.get() {
                store.retire_inactive_launches(active.as_ref())?;
            }
            store.retirement_epoch = epoch;
        }
        self.flush_departed_askers(store)
    }

    /// Record which launches with answerable questions have ended. Unlike wake work,
    /// this is user-visible catalog state.
    fn flush_departed_askers(&self, store: &mut store::Store) -> Result<()> {
        let epoch = self.retirement_epoch.load(Ordering::Acquire);
        if store.asker_epoch != epoch {
            if let Some(active) = self.launch_active.get()
                && store.retire_askers(active.as_ref())?
            {
                self.invalidate();
            }
            store.asker_epoch = epoch;
        }
        Ok(())
    }

    fn acquire_store(
        &self,
        deadline: Instant,
        cancelled: &impl Fn() -> bool,
    ) -> std::result::Result<StoreGuard<'_>, StoreAdmission> {
        let mut writer = self.checkout_store(deadline, cancelled)?;
        if writer.store.is_none() {
            let mut store =
                store::Store::open_for(&self.root, &self.session_id, self.uploads.clone())
                    .map_err(StoreAdmission::Storage)?;
            store.launch_active = Some(self.launch_active.clone());
            writer.store = Some(store);
        }
        if cancelled() {
            return Err(StoreAdmission::Cancelled);
        }
        Ok(writer)
    }

    fn checkout_store(
        &self,
        deadline: Instant,
        cancelled: &impl Fn() -> bool,
    ) -> std::result::Result<StoreGuard<'_>, StoreAdmission> {
        loop {
            if cancelled() {
                return Err(StoreAdmission::Cancelled);
            }
            let mut slot = self.store.lock().unwrap();
            if let StoreSlot::Idle(store) = &mut *slot {
                let writer = StoreGuard {
                    engine: self,
                    store: store.take(),
                };
                *slot = StoreSlot::Busy;
                return Ok(writer);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(StoreAdmission::Busy);
            }
            drop(
                self.store_ready
                    .wait_timeout(slot, remaining.min(CANCEL_CHECK))
                    .unwrap(),
            );
        }
    }

    #[cfg(test)]
    fn with_store<T>(&self, operation: impl FnOnce(&mut store::Store) -> Result<T>) -> Result<T> {
        let mut writer = self
            .acquire_store(Instant::now() + STORE_WAIT, &|| false)
            .map_err(StoreAdmission::into_error)?;
        operation(writer.store.as_mut().unwrap())
    }

    pub(crate) fn catalog_request(
        &self,
        read: CatalogRead<'_>,
        actor_id: &str,
        limit: u16,
        wait_ms: u32,
        workspaces: impl Fn() -> Result<BTreeSet<String>>,
        cancelled: impl Fn() -> bool,
    ) -> Result<ChannelResponse> {
        let admission = match read {
            CatalogRead::Snapshot(_) => &self.requests,
            CatalogRead::Changes(_) => &self.subscriptions,
        };
        let started = Instant::now();
        let deadline = started + Duration::from_millis(u64::from(wait_ms));
        let _permit = match read {
            CatalogRead::Snapshot(_) => admission.acquire(started + PERMIT_WAIT, &cancelled)?,
            CatalogRead::Changes(_) if wait_ms == 0 => admission.acquire_immediate(&cancelled)?,
            CatalogRead::Changes(_) => {
                admission.acquire(deadline.min(started + PERMIT_WAIT), &cancelled)?
            }
        };
        let read_deadline = if wait_ms == 0 {
            Instant::now() + STORE_WAIT
        } else {
            deadline
        };
        let mut waiting = false;
        let mut acquired = false;
        loop {
            let observed = *self.generation.lock().unwrap();
            let mut writer = self
                .acquire_store(read_deadline.min(Instant::now() + STORE_WAIT), &cancelled)
                .map_err(|error| {
                    if acquired {
                        error.into_error()
                    } else {
                        error.into_admission_error()
                    }
                })?;
            acquired = true;
            let epoch = self.catalog_epoch.load(Ordering::Acquire);
            let store = writer.store.as_mut().unwrap();
            if store.catalog_epoch != Some(epoch) {
                store.sync_catalog(workspaces()?, actor_id)?;
                store.catalog_epoch = Some(epoch);
            }
            self.flush_departed_askers(store)?;
            let page = store.read_catalog(read, actor_id, limit)?;
            drop(writer);
            ensure!(!cancelled(), "channel catalog request disconnected");
            if self.catalog_epoch.load(Ordering::Acquire) != epoch {
                // A committed closure crossed the read. Never return its old live entries.
                if Instant::now() >= read_deadline {
                    // This request already read and may have synced the catalog; it is
                    // not a pre-dispatch admission refusal.
                    return Err(anyhow::anyhow!("channel store busy"));
                }
                continue;
            }
            // A filtered journal tail can advance the cursor without yielding a visible change.
            // Return that progress rather than scanning it again after every wake.
            if !matches!(
                (&page, read),
                (ChannelResponse::CatalogChanges { changes, cursor, .. }, CatalogRead::Changes(after))
                    if changes.is_empty() && cursor == after
            ) || Instant::now() >= deadline
            {
                return Ok(page);
            }
            if !waiting {
                crate::diagnostics::record("channels.catalog", None, "waiting");
                waiting = true;
            }
            self.wait_for_change(observed, deadline, &cancelled);
            ensure!(!cancelled(), "channel catalog request disconnected");
            if Instant::now() >= deadline {
                // This empty page keeps the caller's cursor; a concurrent commit
                // will be read on renewal. No second store admission is needed.
                return Ok(page);
            }
        }
    }

    fn wait_for_change(&self, observed: u64, deadline: Instant, cancelled: &impl Fn() -> bool) {
        while !cancelled() {
            let generation = self.generation.lock().unwrap();
            let remaining = deadline.saturating_duration_since(Instant::now());
            if *generation != observed || remaining.is_zero() {
                return;
            }
            drop(
                self.changed
                    .wait_timeout(generation, remaining.min(CANCEL_CHECK))
                    .unwrap(),
            );
        }
    }

    fn subscribe(
        &self,
        subscription: Subscription,
        admit: impl Fn(&str) -> Result<ChannelAuthority>,
        workspace_open: impl Fn(&str) -> bool,
        cancelled: impl Fn() -> bool,
        caller_workspace: Option<&str>,
    ) -> Result<ChannelResponse> {
        let Subscription {
            channel_id,
            after,
            limit,
            deadline,
            supports_questions,
        } = subscription;
        let supplied = after.map(|cursor| cursor.sequence);
        let mut after = supplied;
        let mut read_once = false;
        loop {
            // Capture before reading; a commit during observation must prevent sleeping.
            let observed = *self.generation.lock().unwrap();
            let mut writer =
                match self.acquire_store(deadline.min(Instant::now() + STORE_WAIT), &cancelled) {
                    Ok(writer) => {
                        read_once = true;
                        writer
                    }
                    Err(StoreAdmission::Cancelled) => break,
                    Err(error) => {
                        return Err(if read_once {
                            error.into_error()
                        } else {
                            error.into_admission_error()
                        });
                    }
                };
            let result = writer.run(&workspace_open, |store| {
                store.changes(
                    &channel_id,
                    after,
                    limit,
                    supports_questions,
                    &admit,
                    caller_workspace,
                )
            });
            drop(writer);
            let (sequence, changes, more, open) = match result {
                Ok(page) => page,
                Err(error) if error.is::<ChannelAccessLost>() => break,
                Err(error) => return Err(error),
            };
            if !changes.is_empty() || !open || Instant::now() >= deadline {
                return Ok(ChannelResponse::Changes {
                    cursor: ChannelCursor {
                        channel_id,
                        sequence,
                    },
                    changes,
                    more,
                    status: if open || more {
                        ChannelSubscriptionStatus::Active
                    } else {
                        ChannelSubscriptionStatus::Closed
                    },
                });
            }
            after = Some(sequence);
            self.wait_for_change(observed, deadline, &cancelled);
        }
        Ok(ChannelResponse::Changes {
            cursor: ChannelCursor {
                channel_id,
                sequence: supplied.unwrap_or(0),
            },
            changes: Vec::new(),
            more: false,
            status: ChannelSubscriptionStatus::Closed,
        })
    }
}

/// The notification envelope carries a display label, not the exact session name
/// used to derive the native endpoint. Preserve runtime IDs without truncation.
fn attention_session(session: &SessionInfo) -> SessionInfo {
    SessionInfo {
        name: session.name[..session.name.floor_char_boundary(1024)].to_owned(),
        session_id: session.session_id.clone(),
        daemon_id: session.daemon_id.clone(),
        session_instance_id: session.session_instance_id.clone(),
    }
}

/// Advance a bounded batch of durable attention independently of any live session.
/// Returns the next useful Unix-ms deadline. Host saturation is shared across roots,
/// but every root still gets a chance to expire its own oldest pending events.
pub(crate) fn deliver_channel_attention(
    root: &Path,
    service: &crate::notifications::NotificationService,
    legacy_origin: impl Fn() -> Result<SessionInfo>,
    host_retry_at: &mut u64,
    cancelled: &impl Fn() -> bool,
) -> Result<Option<u64>> {
    use crate::notifications::{CHANNEL_ATTENTION_RETRY_MS, ChannelAttentionCapacity};

    if cancelled() {
        return Ok(None);
    }
    let Some(outbox) = store::AttentionStore::open(root)? else {
        return Ok(None);
    };
    for _ in 0..16 {
        if cancelled() {
            return Ok(None);
        }
        let Some(event) = outbox.next()? else {
            return Ok(None);
        };
        let now = store::unix_time_ms()?;
        let at = event.posted_at_ms;
        let expires = at.saturating_add(CHANNEL_ATTENTION_RETRY_MS);
        let has_origin = event.origin.is_some();
        if now >= expires {
            outbox.finish(&event.message_id, has_origin)?;
            continue;
        }
        if now < *host_retry_at {
            return Ok(Some(expires.min(*host_retry_at)));
        }
        let id = event.message_id;
        let source = ChannelNotificationSource {
            session: match event.origin {
                Some(origin) => origin,
                None => legacy_origin()?,
            },
            workspace_id: event.workspace_id,
            channel_id: event.channel_id,
            message_id: id.clone(),
            sequence: event.sequence,
            intent: event.intent,
        };
        // The SELECT has ended. Never hold a SQLite statement, transaction, or
        // registry writer while waiting for the host's durable acknowledgement.
        let content = crate::notifications::NotificationContent {
            workspace_name: event.workspace_name,
            window_name: None,
            agent_name: event.author_name,
            channel_name: event.channel_name,
            message_text: event.body,
        };
        if let Err(error) =
            service.record_channel_attention_with_content(source, content, at, &|| !cancelled())
        {
            if cancelled() {
                return Ok(None);
            }
            let now = store::unix_time_ms()?;
            *host_retry_at = match error.downcast_ref::<ChannelAttentionCapacity>() {
                Some(capacity) => capacity.next_expiry_ms.max(now.saturating_add(25)),
                None => {
                    crate::diagnostics::record("channels.attention", None, "deferred");
                    now.saturating_add(1_000)
                }
            };
            return Ok(Some(expires.min(*host_retry_at)));
        }
        // If this write fails (or the process exits before it), the next scan
        // repeats the same immutable event; the host owns deduplication.
        outbox.finish(&id, has_origin)?;
    }
    Ok(Some(store::unix_time_ms()?))
}

/// Pre-dispatch refusal from bounded session channel admission.
///
/// Callers may retry only work whose re-dispatch is safe; the refused request
/// produced no channel mutation or receipt.
#[derive(Debug)]
pub(crate) enum ChannelAdmission {
    /// The session channel store remained occupied through its admission wait.
    StoreBusy,
    /// A bounded session request/subscription or shared thumbnail worker limit was occupied.
    Capacity,
}

impl ChannelAdmission {
    /// Stable occupied-target identity carried in typed `RequestFailure::Busy` replies.
    pub(crate) fn target_id(&self) -> &'static str {
        match self {
            Self::StoreBusy => "channel-store",
            Self::Capacity => "channel-requests",
        }
    }
}

impl std::fmt::Display for ChannelAdmission {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::StoreBusy => "channel store busy",
            Self::Capacity => "channel request capacity exceeded",
        })
    }
}

impl std::error::Error for ChannelAdmission {}

enum StoreAdmission {
    Busy,
    Cancelled,
    Storage(anyhow::Error),
}

impl StoreAdmission {
    fn into_error(self) -> anyhow::Error {
        match self {
            Self::Busy => anyhow::anyhow!("channel store busy"),
            Self::Cancelled => anyhow::anyhow!("channel request cancelled"),
            Self::Storage(error) => error,
        }
    }

    fn into_admission_error(self) -> anyhow::Error {
        match self {
            Self::Busy => anyhow::Error::new(ChannelAdmission::StoreBusy),
            other => other.into_error(),
        }
    }
}

impl StoreGuard<'_> {
    fn run<T>(
        &mut self,
        workspace_open: &impl Fn(&str) -> bool,
        operation: impl FnOnce(&mut store::Store) -> Result<T>,
    ) -> Result<T> {
        let store = self.store.as_mut().unwrap();
        self.engine.flush_retirements(store, workspace_open)?;
        let before = (store.retirement_epoch, store.asker_epoch);
        let result = operation(store);
        // Admission can freeze recipients before retirement, and the capacity check
        // can consume the retirement epoch before inserting that post's work.
        (store.retirement_epoch, store.asker_epoch) = before;
        if self
            .engine
            .flush_retirements(store, workspace_open)
            .is_err()
        {
            crate::diagnostics::record("channels.retirement", None, "deferred");
        }
        result
    }
}

struct Permit<'a>(&'a AtomicUsize);

impl<'a> Permit<'a> {
    fn acquire(active: &'a AtomicUsize, limit: usize) -> Result<Self> {
        Self::try_acquire(active, limit)
            .ok_or_else(|| anyhow::Error::new(ChannelAdmission::Capacity))
    }

    fn try_acquire(active: &'a AtomicUsize, limit: usize) -> Option<Self> {
        active
            .fetch_update(Ordering::Acquire, Ordering::Relaxed, |active| {
                (active < limit).then_some(active + 1)
            })
            .ok()
            .map(|_| Self(active))
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

fn validate_image(upload: &AttachmentUpload) -> Result<()> {
    match upload.media_type {
        AttachmentMediaType::Png => {
            const MAX_DIMENSION: u32 = 4096;
            const MAX_DECODED: usize = 32 * 1024 * 1024;
            let mut options = png::DecodeOptions::default();
            options.set_ignore_checksums(false);
            options.set_skip_ancillary_crc_failures(false);
            options.set_ignore_text_chunk(true);
            options.set_ignore_iccp_chunk(true);
            let mut decoder = png::Decoder::new_with_options(Cursor::new(&upload.bytes), options);
            decoder.set_limits(png::Limits { bytes: 1024 * 1024 });
            let mut reader = decoder
                .read_info()
                .map_err(|_| anyhow::anyhow!("invalid PNG attachment"))?;
            let info = reader.info();
            ensure!(
                info.width <= MAX_DIMENSION
                    && info.height <= MAX_DIMENSION
                    && reader
                        .output_buffer_size()
                        .is_some_and(|size| size <= MAX_DECODED),
                "PNG attachment dimensions exceed limits"
            );
            ensure!(
                info.animation_control.is_none() && info.frame_control.is_none(),
                "animated PNG attachments are unsupported"
            );
            while reader
                .next_row()
                .map_err(|_| anyhow::anyhow!("invalid PNG attachment"))?
                .is_some()
            {}
            reader
                .finish()
                .map_err(|_| anyhow::anyhow!("invalid PNG attachment"))?;
            ensure!(
                reader.info().animation_control.is_none() && reader.info().frame_control.is_none(),
                "animated PNG attachments are unsupported"
            );
        }
        AttachmentMediaType::File => anyhow::bail!("legacy uploads require a PNG raster"),
    }
    Ok(())
}
