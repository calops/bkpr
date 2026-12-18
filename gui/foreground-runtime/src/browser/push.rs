use super::{Catalog, Page, PaneBrowser, reconnect::LoadEndpoint, rows};
use crate::{EndpointRequest, FiniteWork, PaneCatalog, SavedProfile, SessionEntry, SessionRefused};
use anyhow::{Result, ensure};
use bkpr_foreground_transport::{
    HostPush, NotificationDestination, PushDestinationInfo, PushEndpointPolicy, PushHostError,
    PushJobDiagnostic, PushRevision, PushSubscription, new_push_request_id, notification_catalog,
};
use bkpr_mobile_preview::{PushDestination, PushDistributor as DistributorRow, PushHost};
use slint::{Model, SharedString, Timer, TimerMode};
use std::{
    collections::HashMap,
    future::Future,
    rc::Rc,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const TAP_UNAVAILABLE: &str = "Notification session is no longer available.";
const TAP_DESTINATION_MISMATCH: &str = "Notification destination is no longer available.";
const TAP_WORKSPACE_UNAVAILABLE: &str = "Notification workspace is no longer available.";

fn tap_notice(error: &anyhow::Error) -> SharedString {
    error.downcast_ref::<SessionRefused>().map_or_else(
        || TAP_UNAVAILABLE.into(),
        |refused| refused.to_string().into(),
    )
}
const PAIR_WAITING: &str = "Waiting for encrypted confirmation…";
const CHANGE_UNKNOWN: &str = "Host change unconfirmed. View paired devices before trying again.";
const PAIR_EXPIRED: &str = "Pairing expired without encrypted confirmation. View paired devices and revoke the pending device before retrying.";
const REGISTRATION_EXPIRED: &str =
    "Distributor did not provide an endpoint. Check its connection and retry pairing.";
const REVOKED: &str = "Destination revoked. Already dispatched notifications cannot be recalled.";

/// One installed UnifiedPush distributor offered in the device's settings.
pub struct PushDistributor {
    /// Opaque Android package identifier selected by the user.
    pub id: String,
    /// Human-readable Android application label.
    pub label: String,
    /// Full-color launcher artwork from the device, in premultiplied RGBA.
    pub icon: Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>>,
}

/// Locally decrypted proof for one exact pending host generation.
pub struct PushChallenge {
    /// Secret nonce received only through the encrypted transport.
    pub nonce: String,
    /// Host-issued proof deadline, checked against the trusted management receipt.
    pub expires_at_ms: u64,
}

/// Minimal reference received on an actual Android notification tap.
#[derive(Clone, Debug)]
pub struct PushTap {
    /// App-private connector instance; never an SSH endpoint.
    pub instance: String,
    /// Durable host notification store identity.
    pub store_id: String,
    /// Persistent logical session identity, resolved against the original runtime before navigation.
    pub session_id: String,
    /// Exact durable notification record identity.
    pub notification_id: String,
    /// Android-reported destination kind (`chat` or `workspace`), if carried by the alert.
    pub destination: Option<String>,
    /// Owning workspace identity carried by the notification payload.
    pub workspace_id: Option<String>,
    /// Owning channel identity for a chat notification.
    pub channel_id: Option<String>,
    /// Original committed message identity for a chat notification.
    pub message_id: Option<String>,
    /// Original committed message sequence for a chat notification.
    pub sequence: Option<u64>,
}

fn tap_matches_destination(tap: &PushTap, destination: &NotificationDestination) -> bool {
    match tap.destination.as_deref() {
        None => {}
        Some("chat") if matches!(destination, NotificationDestination::Chat { .. }) => {}
        Some("workspace") if matches!(destination, NotificationDestination::Workspace { .. }) => {}
        Some(_) => return false,
    }
    match destination {
        NotificationDestination::Chat {
            workspace_id,
            channel_id,
            message_id,
            sequence,
        } => {
            if tap
                .workspace_id
                .as_deref()
                .is_some_and(|value| value != workspace_id)
                || tap
                    .channel_id
                    .as_deref()
                    .is_some_and(|value| value != channel_id.as_ref())
                || tap
                    .message_id
                    .as_deref()
                    .is_some_and(|value| value != message_id.as_ref())
                || tap.sequence.is_some_and(|value| value != *sequence)
            {
                return false;
            }
            if tap.destination.as_deref() == Some("chat")
                && (tap.workspace_id.as_deref() != Some(workspace_id.as_str())
                    || tap.channel_id.as_deref() != Some(channel_id.as_ref())
                    || tap.message_id.as_deref() != Some(message_id.as_ref()))
            {
                return false;
            }
            true
        }
        NotificationDestination::Workspace { workspace_id } => {
            if tap.channel_id.is_some() || tap.message_id.is_some() || tap.sequence.is_some() {
                return false;
            }
            match (tap.workspace_id.as_deref(), workspace_id.as_deref()) {
                (Some(expected), Some(actual)) if expected != actual => false,
                (Some(_), None) => false,
                _ => true,
            }
        }
    }
}

/// App-local connector operations. Called on a worker; no method may open SSH.
pub trait PushPlatform: Send + Sync {
    /// Enumerate installed distributors without registering any instance.
    fn distributors(&self) -> Result<Vec<PushDistributor>>;
    /// Whether Android can currently present notifications from this app.
    fn notifications_allowed(&self) -> Result<bool>;
    /// Ask Android for notification permission after an explicit user action.
    fn request_permission(&self) -> Result<()>;
    /// Register the explicit selection with a host's verified VAPID key.
    fn register(&self, instance: &str, distributor: &str, vapid: &str) -> Result<()>;
    /// Stop local presentation and unregister this exact instance.
    fn unregister(&self, instance: &str) -> Result<()>;
    /// Return the exact host revision awaiting explicit verification before local cleanup.
    fn pending_revoke(&self, instance: &str) -> Result<Option<PushRevision>>;
    /// Journal the requested revision against the current connector before attempting host revoke.
    fn prepare_revoke(&self, instance: &str, revision: &PushRevision) -> Result<()>;
    /// Resolve only a matching journal entry after a fresh host list; optionally unregister its connector.
    fn resolve_revoke(
        &self,
        instance: &str,
        revision: &PushRevision,
        unregister: bool,
    ) -> Result<()>;
    /// Return the current app-local registration status, independent of host proof.
    fn registration_status(&self, instance: &str) -> Result<Option<String>>;
    /// Read the private subscription after the distributor reports it ready.
    fn endpoint(&self, instance: &str) -> Result<Option<PushSubscription>>;
    /// Read only the decrypted challenge for the specified pending host generation.
    fn challenge(
        &self,
        instance: &str,
        destination: &str,
        generation: u64,
    ) -> Result<Option<PushChallenge>>;
    /// Return proof committed for the exact current connector subscription.
    fn confirmed_destination(&self, instance: &str) -> Result<Option<PushRevision>>;
    /// Persist the exact proof after host verification; nonce must still match this connector's challenge.
    fn mark_confirmed(&self, instance: &str, proof: &PushRevision, nonce: &str) -> Result<()>;
    /// Take one pending explicit tap, not a notification arrival.
    fn take_tap(&self) -> Result<Option<PushTap>>;
}

#[derive(Clone)]
pub(super) struct Target {
    profile: SavedProfile,
    credential: String,
    load: Arc<LoadEndpoint>,
    instance: String,
}

impl Target {
    pub(super) fn new(profile: SavedProfile, credential: String, load: Arc<LoadEndpoint>) -> Self {
        let instance = profile.notification_instance(&credential);
        Self {
            profile,
            credential,
            load,
            instance,
        }
    }

    fn id(&self) -> &str {
        self.profile.id()
    }

    fn device_label(&self) -> String {
        format!("Bkpr Android {}", self.instance)
    }

    async fn endpoint(&self) -> Result<Arc<EndpointRequest>> {
        let (load, profile, credential) = (
            self.load.clone(),
            self.profile.clone(),
            self.credential.clone(),
        );
        tokio::task::spawn_blocking(move || load(profile, &credential).map(Arc::new))
            .await
            .map_err(|_| PushHostError::Authority)?
            .map_err(|_| PushHostError::Authority.into())
    }
}

fn host_push(endpoint: &EndpointRequest) -> HostPush<'_> {
    HostPush::new(&endpoint.config, &endpoint.pin, &endpoint.identity)
}

struct Intent {
    policy: PushEndpointPolicy,
    replaces: Option<PushRevision>,
    expires_at_ms: u64,
}

#[derive(Default)]
struct HostState {
    destinations: Vec<PushDestinationInfo>,
    listed: bool,
    registration: Option<String>,
    confirmed: Option<PushRevision>,
    expected_subscription: Option<Arc<PushSubscription>>,
    intent: Option<Intent>,
    note: &'static str,
    needs_refresh: bool,
    revoke_pending: bool,
    pairing_error: Option<String>,
    checked_at_ms: u64,
}

impl HostState {
    fn expire_registration(&mut self, now: u64) {
        if self
            .intent
            .as_ref()
            .is_some_and(|intent| intent.expires_at_ms <= now)
        {
            self.intent = None;
            self.pairing_error = Some(REGISTRATION_EXPIRED.into());
        }
    }

    fn take_registration(&mut self, now: u64) -> Option<Intent> {
        self.expire_registration(now);
        self.intent.take()
    }

    fn apply_revoke(
        &mut self,
        selected: &PushRevision,
        result: Result<Option<(Vec<PushDestinationInfo>, RevokeCleanup)>>,
    ) {
        self.pairing_error = None;
        match result {
            Ok(Some((fresh, cleanup))) => {
                self.destinations = fresh;
                self.revoke_pending = cleanup.pending;
                self.note = if cleanup.note.is_empty() {
                    REVOKED
                } else {
                    cleanup.note
                };
            }
            Ok(None) => {
                if let Some(row) = self
                    .destinations
                    .iter_mut()
                    .find(|row| same_revision(row, selected))
                {
                    row.state = "revoked".into();
                }
                self.needs_refresh = true;
                self.note =
                    "Host destination revoked. View paired devices to verify local cleanup.";
            }
            Err(error) => mark_change_failure(self, &error),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Activity {
    Snapshot,
    Read,
    Register,
    Enroll,
    Confirm,
    Revoke,
    Tap,
}

impl Activity {
    fn mutation(self) -> bool {
        matches!(self, Self::Enroll | Self::Confirm | Self::Revoke)
    }
}

#[derive(Default)]
pub(super) struct Notifications {
    platform: Option<Arc<dyn PushPlatform>>,
    worker: Option<FiniteWork>,
    active: Option<(Activity, Option<String>)>,
    hosts: HashMap<String, HostState>,
    distributors: Vec<PushDistributor>,
    allowed: bool,
    platform_ready: bool,
    platform_error: bool,
    dirty: bool,
    retired: Vec<String>,
    pairing_timer: Timer,
    retire_candidates: HashMap<String, String>,
}

struct LocalHost {
    id: String,
    instance: String,
    endpoint: bool,
    pending: Option<PushDestinationInfo>,
    expected_subscription: Option<Arc<PushSubscription>>,
}

struct Snapshot {
    distributors: Vec<PushDistributor>,
    allowed: bool,
    registrations: Vec<LocalRegistration>,
    action: Option<LocalAction>,
    tap: Option<PushTap>,
    cleanup_failed: bool,
}

struct LocalRegistration {
    host: String,
    status: Option<String>,
    confirmed: Option<PushRevision>,
    revoke_pending: bool,
}

enum LocalAction {
    Enroll(String, PushSubscription),
    Confirm(String, PushRevision, String),
}

fn same_revision(row: &PushDestinationInfo, revision: &PushRevision) -> bool {
    row.destination_id == revision.destination_id && row.generation == revision.generation
}

fn revision(row: &PushDestinationInfo) -> PushRevision {
    PushRevision {
        destination_id: row.destination_id.clone(),
        generation: row.generation,
    }
}

fn subscription_revision(row: &PushDestinationInfo) -> PushRevision {
    PushRevision {
        destination_id: row.destination_id.clone(),
        generation: row.subscription_generation.unwrap_or(row.generation),
    }
}

fn same_subscription(row: &PushDestinationInfo, proof: &PushRevision) -> bool {
    row.destination_id == proof.destination_id
        && row.subscription_generation.unwrap_or(row.generation) == proof.generation
}

fn own_rows<'a>(
    destinations: &'a [PushDestinationInfo],
    label: &'a str,
) -> impl Iterator<Item = &'a PushDestinationInfo> {
    destinations
        .iter()
        .filter(|row| row.device_label.as_deref() == Some(label))
}

fn current(rows: &[PushDestinationInfo], label: &str) -> Result<Option<PushRevision>> {
    let mut active = own_rows(rows, label).filter(|row| row.state == "active");
    let first = active.next();
    ensure!(
        active.next().is_none(),
        "Multiple active destination identities; revoke the unwanted rows first."
    );
    if let Some(first) = first {
        return Ok(Some(revision(first)));
    }
    let mut expired = own_rows(rows, label).filter(|row| row.state == "expired");
    let first = expired.next();
    if let Some(first) = first {
        ensure!(
            expired.all(|row| row.destination_id == first.destination_id),
            "Multiple expired destination identities; revoke the unwanted rows first."
        );
    }
    Ok(first.map(revision))
}

fn pending(rows: &[PushDestinationInfo], label: &str) -> Option<PushDestinationInfo> {
    let mut pending = own_rows(rows, label).filter(|row| row.state == "pending");
    let row = pending.next()?;
    pending.next().is_none().then(|| row.clone())
}

fn pairing_error(
    destinations: &[PushDestinationInfo],
    label: &str,
    jobs: &[PushJobDiagnostic],
    now: u64,
) -> Option<String> {
    let rows = || own_rows(destinations, label);
    let Some(row) = rows().find(|row| row.state == "pending") else {
        return (rows().any(|row| row.state == "expired")
            && !rows().any(|row| row.state == "active"))
        .then(|| PAIR_EXPIRED.into());
    };
    if row.challenge_expires_at_ms <= now {
        return Some(PAIR_EXPIRED.into());
    }
    let job = jobs.iter().find(|job| {
        job.kind == "challenge"
            && job.destination_id == row.destination_id
            && job.generation == row.generation
    })?;
    let detail = match job.state.as_str() {
        "rejected" => job
            .result
            .as_deref()
            .and_then(|code| code.strip_prefix("provider_http_"))
            .and_then(|status| status.parse::<u16>().ok())
            .filter(|status| (400..600).contains(status))
            .map_or_else(
                || "Push provider rejected the encrypted confirmation.".into(),
                |status| {
                    format!("Push provider rejected the encrypted confirmation (HTTP {status}).")
                },
            ),
        "not_sent" => "Host could not send the encrypted confirmation.".into(),
        "unknown" => "Delivery of the encrypted confirmation is unconfirmed.".into(),
        "expired" | "revoked" => return Some(PAIR_EXPIRED.into()),
        _ => return None,
    };
    Some(format!(
        "{detail} View paired devices and revoke the pending device before retrying."
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RevokeProof {
    Unconfirmed,
    StillRevocable,
    RevokedShared,
    RevokedExclusive,
}

fn revoke_proof(rows: &[PushDestinationInfo], label: &str, selected: &PushRevision) -> RevokeProof {
    let Some(row) = own_rows(rows, label).find(|row| same_revision(row, selected)) else {
        // The list retains only a bounded set of retired rows. Omission is not proof.
        return RevokeProof::Unconfirmed;
    };
    if row.state != "revoked" {
        return RevokeProof::StillRevocable;
    }
    if own_rows(rows, label).any(revocable) {
        return RevokeProof::RevokedShared;
    }
    RevokeProof::RevokedExclusive
}

#[derive(Default)]
struct RevokeCleanup {
    pending: bool,
    note: &'static str,
}

fn reconcile_revoke(
    platform: &dyn PushPlatform,
    target: &Target,
    rows: &[PushDestinationInfo],
) -> RevokeCleanup {
    const FAILED: RevokeCleanup = RevokeCleanup {
        pending: true,
        note: "Local distributor cleanup was not confirmed. View paired devices again.",
    };
    let revision = match platform.pending_revoke(&target.instance) {
        Ok(Some(revision)) => revision,
        Ok(None) => return RevokeCleanup::default(),
        Err(_) => return FAILED,
    };
    let (unregister, note) = match revoke_proof(rows, &target.device_label(), &revision) {
        RevokeProof::Unconfirmed => {
            return RevokeCleanup {
                pending: true,
                note: "The host list did not verify this revocation. Local registration was kept.",
            };
        }
        RevokeProof::StillRevocable => (
            false,
            "Destination is not revoked. Local registration was kept.",
        ),
        RevokeProof::RevokedShared => (
            false,
            "Destination revoked. Another destination for this device remains.",
        ),
        RevokeProof::RevokedExclusive => (true, REVOKED),
    };
    if platform
        .resolve_revoke(&target.instance, &revision, unregister)
        .is_err()
    {
        return FAILED;
    }
    RevokeCleanup {
        pending: false,
        note,
    }
}

fn matching_challenge(
    platform: &dyn PushPlatform,
    instance: &str,
    proof: &PushRevision,
    expires_at_ms: u64,
) -> Result<Option<PushChallenge>> {
    if expires_at_ms <= now_ms() {
        return Ok(None);
    }
    Ok(platform
        .challenge(instance, &proof.destination_id, proof.generation)?
        .filter(|challenge| challenge.expires_at_ms == expires_at_ms))
}

fn recover_confirmed(
    platform: &dyn PushPlatform,
    target: &Target,
    rows: &[PushDestinationInfo],
    expected_subscription: Option<&PushSubscription>,
) -> Result<()> {
    let label = target.device_label();
    let mut own =
        own_rows(rows, &label).filter(|row| matches!(row.state.as_str(), "active" | "pending"));
    let Some(row) = own
        .next()
        .filter(|row| row.state == "active" && own.next().is_none())
    else {
        return Ok(());
    };
    let proof = subscription_revision(row);
    if platform.confirmed_destination(&target.instance)?.as_ref() != Some(&proof)
        && let Some(challenge) = matching_challenge(
            platform,
            &target.instance,
            &proof,
            row.challenge_expires_at_ms,
        )?
        && (expected_subscription.is_none()
            || platform.endpoint(&target.instance)?.as_ref() == expected_subscription)
    {
        // This read already proved host activation; there is no host mutation to replay.
        platform.mark_confirmed(&target.instance, &proof, &challenge.nonce)?;
    }
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| duration.as_millis().try_into().ok())
        .unwrap_or(u64::MAX)
}

fn local_snapshot(
    platform: &dyn PushPlatform,
    hosts: Vec<LocalHost>,
    take_tap: bool,
    retired: Vec<String>,
) -> Result<Snapshot> {
    let mut cleanup_failed = false;
    for instance in retired {
        cleanup_failed |= platform.unregister(&instance).is_err();
    }
    let allowed = platform.notifications_allowed()?;
    let distributors = platform.distributors()?;
    let mut registrations = Vec::with_capacity(hosts.len());
    let mut action = None;
    for host in hosts {
        let status = platform.registration_status(&host.instance)?;
        let confirmed = platform.confirmed_destination(&host.instance)?;
        let revoke_pending = platform.pending_revoke(&host.instance)?.is_some();
        if action.is_none() && !revoke_pending && status.as_deref() == Some("ready") {
            if let Some(row) = host.pending.filter(|row| {
                confirmed
                    .as_ref()
                    .is_none_or(|confirmed| !same_revision(row, confirmed))
            }) {
                let revision = revision(&row);
                if let Some(challenge) = matching_challenge(
                    platform,
                    &host.instance,
                    &revision,
                    row.challenge_expires_at_ms,
                )? && (host.expected_subscription.is_none()
                    || platform.endpoint(&host.instance)?.as_ref()
                        == host.expected_subscription.as_deref())
                {
                    action = Some(LocalAction::Confirm(
                        host.id.clone(),
                        revision,
                        challenge.nonce,
                    ));
                }
            } else if host.endpoint
                && let Some(endpoint) = platform.endpoint(&host.instance)?
            {
                action = Some(LocalAction::Enroll(host.id.clone(), endpoint));
            }
        }
        registrations.push(LocalRegistration {
            host: host.id,
            status,
            confirmed,
            revoke_pending,
        });
    }
    // Do not dequeue an activation while an enrollment continuation owns the worker.
    let tap = if take_tap && action.is_none() {
        platform.take_tap()?
    } else {
        None
    };
    Ok(Snapshot {
        distributors,
        allowed,
        registrations,
        action,
        tap,
        cleanup_failed,
    })
}

impl PaneBrowser {
    /// Attach the Android connector without registering an endpoint or requesting permission.
    pub fn configure_push(self: &Rc<Self>, platform: impl PushPlatform + 'static) {
        self.push.borrow_mut().platform = Some(Arc::new(platform));
        self.view.set_push_supported(true);
        self.push_platform_changed();
    }

    pub(super) fn bind_push_controls(owner: &Rc<Self>) {
        let weak = Rc::downgrade(owner);
        owner.view.on_open_settings(move || {
            if let Some(owner) = weak
                .upgrade()
                .filter(|owner| owner.page.get() == Page::Home && owner.view.get_can_connect())
            {
                owner.cancel_pending_tap();
                owner.show(Page::Settings);
                owner.push_platform_changed();
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_push_platform_changed(move || {
            if let Some(owner) = weak.upgrade() {
                owner.push_platform_changed();
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_push_permission(move || {
            if let Some(owner) = weak.upgrade() {
                owner.request_push_permission();
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_push_list(move |id| {
            if let Some(owner) = weak.upgrade() {
                owner.list_push(&id);
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_push_pair(move |id, distributor, cidrs| {
            if let Some(owner) = weak.upgrade() {
                owner.pair_push(&id, distributor.to_string(), &cidrs);
            }
        });
        let weak = Rc::downgrade(owner);
        owner
            .view
            .on_push_revoke(move |id, destination, generation| {
                if let Some(owner) = weak.upgrade()
                    && let Ok(generation) = generation.parse::<u64>()
                {
                    owner.revoke_push(
                        &id,
                        PushRevision {
                            destination_id: destination.to_string(),
                            generation,
                        },
                    );
                }
            });
    }

    fn targets(&self) -> Option<Vec<Target>> {
        self.connections.borrow().notification_targets()
    }

    fn push_target(&self, id: &str) -> Option<Target> {
        self.targets()?.into_iter().find(|target| target.id() == id)
    }

    fn push_available(&self) -> bool {
        self.view.get_can_connect() && self.terminal_foreground.get()
    }

    pub(super) fn push_platform_changed(self: &Rc<Self>) {
        if self.push.borrow().platform.is_none() {
            return;
        }
        self.push.borrow_mut().dirty = true;
        self.advance_push();
        self.schedule_pairing();
    }

    fn start_push<T: Send + 'static, F: Future<Output = Result<T>>>(
        self: &Rc<Self>,
        activity: Activity,
        host: Option<String>,
        work: impl FnOnce() -> F + Send + 'static,
        complete: impl FnOnce(&Rc<Self>, Result<T>) + 'static,
    ) {
        if !self.push_available() || self.push.borrow().active.is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let mut push = self.push.borrow_mut();
        if activity.mutation()
            && let Some(state) = host.as_ref().and_then(|host| push.hosts.get_mut(host))
        {
            state.pairing_error = None;
        }
        push.active = Some((activity, host));
        let result = FiniteWork::start(&mut push.worker, work, move |result| {
            if let Some(owner) = weak.upgrade() {
                owner.push.borrow_mut().active.take();
                complete(&owner, result);
                owner.publish_push();
                owner.advance_push();
                owner.schedule_pairing();
            }
        });
        if result.is_err() {
            push.active.take();
            push.platform_error = true;
        }
        drop(push);
        self.publish_push();
    }

    fn schedule_pairing(self: &Rc<Self>) {
        let push = self.push.borrow();
        push.pairing_timer.stop();
        if self.page.get() != Page::Settings || !self.push_available() || push.active.is_some() {
            return;
        }
        let Some(target) = self
            .targets()
            .into_iter()
            .flatten()
            .filter(|target| {
                push.hosts.get(target.id()).is_some_and(|state| {
                    !state.needs_refresh
                        && !state.revoke_pending
                        && state.pairing_error.is_none()
                        && (state.intent.is_some()
                            || own_rows(&state.destinations, &target.device_label())
                                .any(|row| row.state == "pending"))
                })
            })
            .min_by_key(|target| push.hosts.get(target.id()).map(|state| state.checked_at_ms))
        else {
            return;
        };
        let weak = Rc::downgrade(self);
        push.pairing_timer
            .start(TimerMode::SingleShot, Duration::from_secs(5), move || {
                let Some(owner) = weak.upgrade() else { return };
                {
                    let mut push = owner.push.borrow_mut();
                    let Some(state) = push.hosts.get_mut(target.id()) else {
                        return;
                    };
                    state.checked_at_ms = now_ms();
                    if state.intent.is_some() {
                        state.expire_registration(now_ms());
                        drop(push);
                        owner.publish_push();
                        owner.schedule_pairing();
                        return;
                    }
                }
                owner.list_push(target.id());
            });
    }

    fn advance_push(self: &Rc<Self>) {
        if !self.push_available() {
            self.publish_push();
            return;
        }
        let targets = self.targets();
        let mut push = self.push.borrow_mut();
        let Some(platform) = push.platform.clone() else {
            return;
        };
        if push.active.is_some() || !push.dirty {
            return;
        }
        push.dirty = false;
        let mut local = Vec::new();
        if let Some(targets) = &targets {
            for target in targets {
                let state = push.hosts.get_mut(target.id());
                if let Some(state) = state {
                    state.expire_registration(now_ms());
                }
                let state = push.hosts.get(target.id());
                local.push(LocalHost {
                    id: target.id().into(),
                    instance: target.instance.clone(),
                    endpoint: state.is_some_and(|s| !s.needs_refresh && s.intent.is_some()),
                    pending: state
                        .filter(|s| !s.needs_refresh)
                        .and_then(|s| pending(&s.destinations, &target.device_label())),
                    expected_subscription: state.and_then(|s| s.expected_subscription.clone()),
                });
            }
        }
        let retired = std::mem::take(&mut push.retired);
        drop(push);
        self.start_push(Activity::Snapshot, None, move || async move {
            local_snapshot(platform.as_ref(), local, targets.is_some(), retired)
        }, Self::apply_push_snapshot);
    }

    fn apply_push_snapshot(self: &Rc<Self>, result: Result<Snapshot>) {
        let Ok(snapshot) = result else {
            self.push.borrow_mut().platform_error = true;
            return;
        };
        {
            let mut push = self.push.borrow_mut();
            push.platform_ready = true;
            push.platform_error = snapshot.cleanup_failed;
            push.distributors = snapshot.distributors;
            push.allowed = snapshot.allowed;
            for entry in snapshot.registrations {
                let state = push.hosts.entry(entry.host).or_default();
                let status = entry.status;
                state.confirmed = entry.confirmed;
                state.revoke_pending = entry.revoke_pending;
                if state.intent.is_some()
                    && matches!(
                        status.as_deref(),
                        Some("failed" | "removed" | "unavailable")
                    )
                {
                    state.intent = None;
                    state.note = "Distributor registration failed. Check the distributor and choose Pair notifications again.";
                }
                state.registration = status;
            }
        }
        match snapshot.action {
            Some(LocalAction::Enroll(id, endpoint)) => self.enroll_push(&id, endpoint),
            Some(LocalAction::Confirm(id, revision, nonce)) => {
                self.confirm_push(&id, revision, nonce)
            }
            None => {
                if let Some(tap) = snapshot.tap {
                    self.navigate_push(tap);
                }
            }
        }
    }

    fn request_push_permission(self: &Rc<Self>) {
        if self.page.get() != Page::Settings {
            return;
        }
        let Some(platform) = self.push.borrow().platform.clone() else {
            return;
        };
        self.start_push(
            Activity::Read,
            None,
            move || async move { platform.request_permission() },
            |owner, result| {
                let mut push = owner.push.borrow_mut();
                push.platform_error = result.is_err();
                push.dirty = result.is_ok();
            },
        );
    }

    fn list_push(self: &Rc<Self>, id: &str) {
        if self.page.get() != Page::Settings {
            return;
        }
        let Some(target) = self.push_target(id) else {
            return;
        };
        let (platform, expected_subscription) = {
            let push = self.push.borrow();
            let Some(platform) = push.platform.clone() else {
                return;
            };
            let expected_subscription = push
                .hosts
                .get(id)
                .and_then(|state| state.expected_subscription.clone());
            (platform, expected_subscription)
        };
        let host = id.to_owned();
        self.start_push(
            Activity::Read,
            Some(host.clone()),
            move || async move {
                let endpoint = target.endpoint().await?;
                let connection = host_push(&endpoint);
                let destinations = connection.list().await?;
                let label = target.device_label();
                let diagnostics = if own_rows(&destinations, &label).any(|row| row.state == "pending") {
                    connection.diagnostics().await?.jobs
                } else {
                    Vec::new()
                };
                let failure = pairing_error(&destinations, &label, &diagnostics, now_ms());
                let mut cleanup = reconcile_revoke(platform.as_ref(), &target, &destinations);
                if cleanup.note.is_empty()
                    && recover_confirmed(
                        platform.as_ref(),
                        &target,
                        &destinations,
                        expected_subscription.as_deref(),
                    )
                    .is_err()
                {
                    cleanup.note = "Host proof accepted; device confirmation was not saved. View paired devices.";
                }
                Ok((destinations, cleanup, failure))
            },
            move |owner, result| {
                let mut push = owner.push.borrow_mut();
                let state = push.hosts.entry(host).or_default();
                match result {
                    Ok((destinations, cleanup, failure)) => {
                        state.pairing_error = failure;
                        state.destinations = destinations;
                        state.listed = true;
                        state.needs_refresh = false;
                        state.revoke_pending = cleanup.pending;
                        state.note = cleanup.note;
                        push.dirty = true;
                    }
                    Err(error) => {
                        state.note = error_note(&error);
                        state.pairing_error = Some(error_note(&error).into());
                    }
                }
            },
        );
    }

    fn pair_push(self: &Rc<Self>, id: &str, distributor: String, cidrs: &str) {
        if self.page.get() != Page::Settings {
            return;
        }
        let Some(target) = self.push_target(id) else {
            return;
        };
        let platform = {
            let push = self.push.borrow();
            if !push.allowed
                || !push.distributors.iter().any(|d| d.id == distributor)
                || push
                    .hosts
                    .get(id)
                    .is_some_and(|state| state.needs_refresh || state.revoke_pending)
            {
                return;
            }
            let Some(platform) = push.platform.clone() else {
                return;
            };
            platform
        };
        let Some(policy) = private_policy(cidrs) else {
            self.push
                .borrow_mut()
                .hosts
                .entry(id.into())
                .or_default()
                .note = "Enter up to eight private CIDRs, separated by commas or spaces.";
            self.publish_push();
            return;
        };
        let host = id.to_owned();
        self.start_push(Activity::Register, Some(host.clone()), move || async move {
            ensure!(platform.pending_revoke(&target.instance)?.is_none(), "local revoke awaits a fresh list");
            let endpoint = target.endpoint().await?;
            let connection = host_push(&endpoint);
            let destinations = connection.list().await?;
            let label = target.device_label();
            let (intent, note) = if own_rows(&destinations, &label).any(|row| row.state == "pending") {
                (None, PAIR_WAITING)
            } else if let Ok(replaces) = current(&destinations, &label) {
                let vapid = connection.public_key().await?;
                if platform.register(&target.instance, &distributor, &vapid).is_err() {
                    (None, "Could not register this distributor. Use the same distributor for other paired hosts or revoke them before switching.")
                } else {
                    (Some(Intent { policy, replaces, expires_at_ms: now_ms().saturating_add(30_000) }), "Waiting for the distributor endpoint…")
                }
            } else {
                (None, "This device has multiple destinations. Revoke the unwanted rows before pairing.")
            };
            Ok((destinations, intent, note))
        }, move |owner, result| {
            let mut push = owner.push.borrow_mut();
            let state = push.hosts.entry(host).or_default();
            match result {
                Ok((destinations, intent, note)) => {
                    state.destinations = destinations;
                    state.intent = intent;
                    state.pairing_error = None;
                    state.note = note;
                    push.dirty = true;
                }
                Err(error) => state.note = error_note(&error),
            }
        });
    }

    fn enroll_push(self: &Rc<Self>, id: &str, subscription: PushSubscription) {
        let Some(target) = self.push_target(id) else {
            return;
        };
        let host = id.to_owned();
        let Some(intent) = self
            .push
            .borrow_mut()
            .hosts
            .get_mut(id)
            .and_then(|state| state.take_registration(now_ms()))
        else {
            return;
        };
        let label = target.device_label();
        let pending_label = label.clone();
        let expected_subscription = Arc::new(subscription.clone());
        self.start_push(
            Activity::Enroll,
            Some(host.clone()),
            move || async move {
                let endpoint = target.endpoint().await?;
                if intent.expires_at_ms <= now_ms() {
                    return Ok(None);
                }
                host_push(&endpoint)
                    .enroll(
                        new_push_request_id()?,
                        subscription,
                        intent.policy,
                        intent.replaces,
                        label,
                    )
                    .await
                    .map(Some)
            },
            move |owner, result| {
                let mut push = owner.push.borrow_mut();
                let state = push.hosts.entry(host).or_default();
                match result {
                    Ok(Some(receipt)) => {
                        state.expected_subscription = Some(expected_subscription);
                        state.pairing_error = None;
                        state.destinations.insert(
                            0,
                            PushDestinationInfo {
                                destination_id: receipt.destination_id,
                                generation: receipt.generation,
                                subscription_generation: None,
                                state: receipt.state,
                                challenge_expires_at_ms: receipt.challenge_expires_at_ms,
                                dropped_jobs: 0,
                                device_label: Some(pending_label),
                                scope: None,
                                kinds: None,
                                enabled: None,
                            },
                        );
                        state.note = PAIR_WAITING;
                        push.dirty = true;
                    }
                    Ok(None) => state.pairing_error = Some(REGISTRATION_EXPIRED.into()),
                    Err(error) => mark_change_failure(state, &error),
                }
            },
        );
    }

    fn confirm_push(self: &Rc<Self>, id: &str, target_revision: PushRevision, nonce: String) {
        let Some(target) = self.push_target(id) else {
            return;
        };
        let Some(platform) = self.push.borrow().platform.clone() else {
            return;
        };
        let host = id.to_owned();
        if self
            .push
            .borrow()
            .hosts
            .get(id)
            .is_some_and(|state| state.revoke_pending)
        {
            return;
        }
        let receipt_revision = target_revision.clone();
        self.start_push(Activity::Confirm, Some(host.clone()), move || async move {
            host_push(target.endpoint().await?.as_ref()).confirm(target_revision.clone(), nonce.clone()).await?;
            Ok(platform.mark_confirmed(&target.instance, &target_revision, &nonce).is_ok())
        }, move |owner, result| {
            let mut push = owner.push.borrow_mut();
            let state = push.hosts.entry(host).or_default();
            match result {
                Ok(local) => {
                    state.pairing_error = None;
                    for row in &mut state.destinations {
                        if same_revision(row, &receipt_revision) {
                            row.state = "active".into();
                        } else if row.destination_id == receipt_revision.destination_id && matches!(row.state.as_str(), "active" | "pending") {
                            row.state = "revoked".into();
                        }
                    }
                    state.expected_subscription = None;
                    if local {
                        state.confirmed = Some(receipt_revision);
                        state.note = "";
                    } else {
                        state.note = "Host proof accepted; device confirmation was not saved. View paired devices.";
                    }
                    push.dirty = true;
                }
                Err(error) => mark_change_failure(state, &error),
            }
        });
    }

    fn revoke_push(self: &Rc<Self>, id: &str, selected: PushRevision) {
        if self.page.get() != Page::Settings
            || !self.push_available()
            || self.push.borrow().active.is_some()
        {
            return;
        }
        let Some(target) = self.push_target(id) else {
            return;
        };
        let (platform, unregister) = {
            let push = self.push.borrow();
            let Some(state) = push
                .hosts
                .get(id)
                .filter(|state| !state.needs_refresh && !state.revoke_pending)
            else {
                return;
            };
            let Some(row) = state
                .destinations
                .iter()
                .find(|row| same_revision(row, &selected) && revocable(row))
            else {
                return;
            };
            let label = target.device_label();
            let unregister = row.device_label.as_deref() == Some(label.as_str());
            let Some(platform) = push.platform.clone() else {
                return;
            };
            (platform, unregister)
        };
        if unregister && let Some(state) = self.push.borrow_mut().hosts.get_mut(id) {
            state.intent = None;
        }
        let host = id.to_owned();
        let receipt_revision = selected.clone();
        self.start_push(
            Activity::Revoke,
            Some(host.clone()),
            move || async move {
                let endpoint = target.endpoint().await?;
                let connection = host_push(&endpoint);
                if unregister {
                    platform.prepare_revoke(&target.instance, &selected)?;
                } else {
                    ensure!(
                        platform.pending_revoke(&target.instance)?.is_none(),
                        "local revoke awaits a fresh list"
                    );
                }
                connection.revoke(selected).await?;
                Ok(connection.list().await.ok().map(|fresh| {
                    let cleanup = reconcile_revoke(platform.as_ref(), &target, &fresh);
                    (fresh, cleanup)
                }))
            },
            move |owner, result| {
                let mut push = owner.push.borrow_mut();
                push.hosts
                    .entry(host)
                    .or_default()
                    .apply_revoke(&receipt_revision, result);
                push.dirty = true;
            },
        );
    }

    fn publish_push(&self) {
        let push = self.push.borrow();
        if push.platform.is_none() {
            return;
        }
        self.view.set_push_busy(push.active.is_some());
        let targets = self.targets();
        self.view
            .set_push_hosts_ready(targets.is_some() && push.platform_ready);
        self.view.set_push_permission_needed(
            push.platform_ready && !push.allowed && !push.distributors.is_empty(),
        );
        self.view.set_push_status(
            if push.platform_error {
                "Android notification settings are not fully available."
            } else if !push.platform_ready {
                "Checking Android notification settings…"
            } else if push.distributors.is_empty() {
                "No UnifiedPush distributor installed. Install and configure one before pairing."
            } else if !push.allowed {
                "Android notification permission is required before pairing."
            } else if targets.is_none() {
                "Load the saved SSH profile and authorize this device key in Manage sessions first."
            } else {
                ""
            }
            .into(),
        );
        self.view
            .set_push_distributors(rows(push.distributors.iter().map(|d| {
                DistributorRow {
                    id: d.id.as_str().into(),
                    label: d.label.as_str().into(),
                    icon: d
                        .icon
                        .clone()
                        .map(slint::Image::from_rgba8_premultiplied)
                        .unwrap_or_default(),
                }
            })));
        let projected: Vec<_> = targets.into_iter().flatten().map(|target| {
            let label = target.device_label();
            let state = push.hosts.get(target.id());
            let has_active = state.is_some_and(|state| own_rows(&state.destinations, &label).any(|row| row.state == "active"));
            let confirmed = state.is_some_and(|s| {
                s.registration.as_deref() == Some("ready") && s.confirmed.as_ref().is_some_and(|rev| {
                    own_rows(&s.destinations, &label).any(|row| row.state == "active" && same_subscription(row, rev))
                })
            });
            let has_pending = state.is_some_and(|state| own_rows(&state.destinations, &label).any(|row| row.state == "pending"));
            let phase = push.active.as_ref().and_then(|(activity, host)| {
                (host.as_deref() == Some(target.id())).then_some(activity)
            });
            let working = match phase {
                Some(Activity::Register) => Some("Connecting to the host and distributor…"),
                Some(Activity::Enroll) => Some("Registering this device with the host…"),
                Some(Activity::Confirm) => Some("Confirming this device…"),
                _ => None,
            };
            let status = match state {
                Some(state) if state.pairing_error.is_some() => state.pairing_error.as_deref().unwrap_or_default(),
                Some(state) if !state.note.is_empty() => state.note,
                Some(state) if state.revoke_pending => "View paired devices to verify the interrupted revocation.",
                Some(state) if matches!(state.registration.as_deref(), Some("removed" | "failed" | "unavailable")) => "Distributor unavailable. Re-pair after restoring the distributor.",
                _ if has_pending => PAIR_WAITING,
                _ if confirmed => "Notifications paired.",
                _ if has_active => "Host destination is active, but device proof has not been verified.",
                _ if state.is_some_and(|s| s.registration.as_deref() == Some("ready") && s.destinations.is_empty()) =>
                    "Distributor registered. View paired devices to verify or complete pairing.",
                _ => "Pair this phone for alerts, or view paired devices to check or revoke an existing pairing.",
            };
            PushHost {
                id: target.id().into(),
                label: slint::format!("{}@{}", target.profile.profile().username(), target.profile.profile().address()),
                status: working.unwrap_or(status).into(),
                show_devices: state.is_some_and(|s| s.listed || !s.destinations.is_empty()),
                pairing: working.is_some() || state.is_some_and(|s| !s.needs_refresh && s.pairing_error.is_none() && (s.intent.is_some() || has_pending)),
                pair_label: if state.is_some_and(|s| s.intent.is_some()) {
                    "Retry pairing"
                } else if has_active { "Re-pair notifications" } else { "Pair notifications" }.into(),
                can_pair: push.allowed && !push.distributors.is_empty() && !has_pending
                    && !state.is_some_and(|s| s.needs_refresh || s.revoke_pending),
                destinations: rows(state.into_iter().flat_map(|state| state.destinations.iter().map(|row| {
                    let device = if row.device_label.as_deref() == Some(label.as_str()) {
                        "This Android device"
                    } else { row.device_label.as_deref().unwrap_or("Unnamed device") };
                    PushDestination {
                        id: row.destination_id.as_str().into(),
                        generation: row.generation.to_string().into(),
                        label: device.into(),
                        state: if row.enabled == Some(false) && row.state == "active" { "active (muted)" } else { row.state.as_str() }.into(),
                        revocable: !state.needs_refresh && !state.revoke_pending && revocable(row),
                    }
                }))),
            }
        }).collect();
        let current = self.view.get_push_hosts();
        if current.row_count() == projected.len()
            && current
                .iter()
                .zip(&projected)
                .all(|(old, new)| old.id == new.id)
        {
            for (index, row) in projected.into_iter().enumerate() {
                current.set_row_data(index, row);
            }
        } else {
            self.view.set_push_hosts(rows(projected.into_iter()));
        }
    }

    pub(super) fn pause_push(&self) {
        let mut push = self.push.borrow_mut();
        push.pairing_timer.stop();
        FiniteWork::cancel(&mut push.worker);
        if let Some((activity, host)) = push.active.take() {
            if let Some(host) = host
                && activity.mutation()
            {
                let state = push.hosts.entry(host).or_default();
                state.note = CHANGE_UNKNOWN;
                state.needs_refresh = true;
            }
            if activity == Activity::Tap {
                self.view.set_notification_notice(TAP_UNAVAILABLE.into());
            }
        }
        push.dirty = true;
        drop(push);
        self.publish_push();
    }

    pub(super) fn cancel_pending_tap(&self) {
        if self
            .push
            .borrow()
            .active
            .as_ref()
            .is_some_and(|(activity, _)| *activity == Activity::Tap)
        {
            self.pause_push();
            self.view.set_notification_notice("".into());
        }
    }

    pub(super) fn invalidate_push_host(&self, host: &str) {
        let candidate = self.push_target(host).map(|target| target.instance);
        self.invalidate_push(Some(host));
        if let Some(instance) = candidate {
            self.push
                .borrow_mut()
                .retire_candidates
                .insert(host.into(), instance);
        }
    }

    pub(super) fn publish_push_profiles(self: &Rc<Self>) {
        if let Some(targets) = self.targets() {
            let mut push = self.push.borrow_mut();
            for (host, instance) in std::mem::take(&mut push.retire_candidates) {
                if !targets
                    .iter()
                    .any(|target| target.id() == host && target.instance == instance)
                {
                    Self::retire_connector(&mut push, instance);
                }
            }
        }
        self.push_platform_changed();
    }

    pub(super) fn invalidate_push_identity(&self, targets: Vec<Target>) {
        self.invalidate_push(None);
        let mut push = self.push.borrow_mut();
        for target in targets {
            Self::retire_connector(&mut push, target.instance);
        }
    }

    fn retire_connector(push: &mut Notifications, instance: String) {
        if push.platform.is_some() && push.retired.len() < 32 && !push.retired.contains(&instance) {
            push.retired.push(instance);
        }
    }

    fn invalidate_push(&self, host: Option<&str>) {
        let mut push = self.push.borrow_mut();
        if push.platform.is_none() {
            return;
        }
        FiniteWork::cancel(&mut push.worker);
        if let Some((activity, Some(affected))) = push.active.take()
            && activity.mutation()
            && host != Some(affected.as_str())
        {
            let state = push.hosts.entry(affected).or_default();
            state.note = CHANGE_UNKNOWN;
            state.needs_refresh = true;
        }
        if let Some(host) = host {
            push.hosts.remove(host);
        } else {
            push.hosts.clear();
        }
        push.dirty = true;
    }

    fn navigate_push(self: &Rc<Self>, tap: PushTap) {
        if self.view.get_profile_open() {
            self.view.set_notification_notice(
                "Finish editing the host and tap the notification again.".into(),
            );
            return;
        }
        self.leave_for_notification();
        let Some(target) = self
            .targets()
            .into_iter()
            .flatten()
            .find(|target| target.instance == tap.instance)
        else {
            self.view.set_notification_notice(TAP_UNAVAILABLE.into());
            return;
        };
        let host = target.id().to_owned();
        let receipt_host = host.clone();
        let Some(platform) = self.push.borrow().platform.clone() else {
            return;
        };
        self.view
            .set_notification_notice("Opening notification session…".into());
        let lookup = tap.clone();
        self.start_push(
            Activity::Tap,
            Some(host),
            move || async move {
                ensure!(
                    platform.registration_status(&lookup.instance)?.as_deref() == Some("ready"),
                    "notification device registration is unavailable"
                );
                let confirmed = platform
                    .confirmed_destination(&lookup.instance)?
                    .ok_or_else(|| anyhow::anyhow!("notification pairing is not confirmed"))?;
                let endpoint = target.endpoint().await?;
                let (sessions, panes, destination) = notification_catalog(
                    host_push(&endpoint),
                    &target.device_label(),
                    &confirmed,
                    &lookup.store_id,
                    &lookup.session_id,
                    &lookup.notification_id,
                )
                .await?;
                ensure!(
                    platform.confirmed_destination(&lookup.instance)?.as_ref() == Some(&confirmed),
                    "notification pairing changed"
                );
                Ok((endpoint, sessions, panes, destination))
            },
            move |owner, result| {
                if owner.page.get() == Page::Home && owner.push_available() {
                    match result {
                        Ok((endpoint, sessions, panes, destination))
                            if tap_matches_destination(&tap, &destination) =>
                        {
                            owner.open_notified_session(
                                &receipt_host,
                                endpoint,
                                sessions,
                                panes,
                                destination,
                            )
                        }
                        Ok(_) => owner
                            .view
                            .set_notification_notice(TAP_DESTINATION_MISMATCH.into()),
                        Err(error) => owner.view.set_notification_notice(tap_notice(&error)),
                    }
                }
            },
        );
    }

    fn leave_for_notification(&self) {
        if self.page.get() == Page::Home {
            return;
        }
        self.view.invoke_back_interrupted();
        let notice = self.retirement_notice();
        if self.page.get() == Page::Workspaces {
            self.save_workspace_scroll();
        }
        self.runtime.borrow_mut().pause();
        self.clear_reader();
        self.refreshing.take();
        self.back_to_home(false);
        if !notice.is_empty() {
            self.view.set_message(notice.into());
        }
    }

    fn open_notified_session(
        self: &Rc<Self>,
        host: &str,
        endpoint: Arc<EndpointRequest>,
        sessions: Vec<SessionEntry>,
        panes: PaneCatalog,
        destination: NotificationDestination,
    ) {
        let mut connections = self.connections.borrow_mut();
        let picks = connections.notification_visit_picks(host);
        let mut remotes = self.remotes.borrow_mut();
        let catalog = if let Some(index) = remotes.index(host) {
            let catalog = &mut remotes.connected[index];
            catalog.apply_sessions(sessions, picks.unwrap_or(&[]));
            catalog
        } else {
            let mut catalog = Catalog::new(host.into(), endpoint, sessions, picks.unwrap_or(&[]));
            catalog.notification_only = picks.is_none();
            remotes.connected.push(catalog);
            remotes
                .connected
                .last_mut()
                .expect("notification visit admitted")
        };
        let usage_expanded = if let Some(index) = catalog.visit_index(&panes.session.session_id) {
            let visit = catalog
                .visits
                .remove(index)
                .expect("located workspace visit");
            self.publish_overview(&visit);
            self.view.set_workspace_scroll(visit.scroll);
            catalog.select_panes(Some(visit.panes.clone()));
            let expanded = visit.usage_expanded;
            catalog.visits.push_front(visit);
            Some(expanded)
        } else {
            self.clear_overview();
            None
        };
        self.view.set_catalog_sessions(catalog.row.sessions.clone());
        remotes.selected = Some(host.into());
        drop(remotes);
        drop(connections);
        if let Some(expanded) = usage_expanded {
            self.view.set_usage_expanded(expanded);
        }
        self.publish_remotes();
        self.view.set_notification_notice("".into());
        self.show(Page::FindingPanes);
        let workspace = destination.workspace_id().map(str::to_owned);
        let workspace_exists = workspace.as_deref().is_none_or(|id| {
            panes
                .workspaces
                .iter()
                .any(|workspace| workspace.workspace_id == id)
        });
        self.apply_workspaces(
            panes,
            workspace
                .as_deref()
                .map_or_else(SharedString::default, Into::into),
            false,
        );
        match destination {
            NotificationDestination::Workspace { .. } => {}
            NotificationDestination::Chat {
                workspace_id,
                channel_id,
                message_id,
                sequence,
            } => {
                if !workspace_exists || !self.select_workspace(&workspace_id) {
                    self.view
                        .set_notification_notice(TAP_WORKSPACE_UNAVAILABLE.into());
                    self.view
                        .set_catalog_status(TAP_WORKSPACE_UNAVAILABLE.into());
                    return;
                }
                self.open_workspace_chat_target(Some(super::chat::ChatTarget {
                    channel_id: channel_id.0,
                    message_id: message_id.0,
                    sequence,
                }));
            }
        }
    }
}

fn revocable(row: &PushDestinationInfo) -> bool {
    matches!(row.state.as_str(), "active" | "pending" | "expired")
}

fn private_policy(input: &str) -> Option<PushEndpointPolicy> {
    if input.len() > 8 * 65 {
        return None;
    }
    let mut allow_private_cidrs = Vec::new();
    for cidr in input
        .split(|c: char| c == ',' || c.is_ascii_whitespace())
        .filter(|cidr| !cidr.is_empty())
    {
        let (ip, bits) = cidr.split_once('/')?;
        let ip = ip.parse::<std::net::IpAddr>().ok()?;
        let maximum = if ip.is_ipv4() { 32 } else { 128 };
        if allow_private_cidrs.len() == 8 || cidr.len() > 64 || bits.parse::<u8>().ok()? > maximum {
            return None;
        }
        allow_private_cidrs.push(cidr.to_owned());
    }
    Some(PushEndpointPolicy {
        allow_private_cidrs,
    })
}

fn error_note(error: &anyhow::Error) -> &'static str {
    match error.downcast_ref::<PushHostError>() {
        Some(PushHostError::Authority) => "Pinned SSH host or account could not be verified.",
        Some(PushHostError::Unsupported) => {
            "This host needs a Bkpr version with mobile notification management."
        }
        Some(PushHostError::Rejected) => {
            "The host did not accept the notification request. View paired devices before trying again."
        }
        Some(PushHostError::Unknown) => CHANGE_UNKNOWN,
        _ => "Host notifications are unavailable.",
    }
}

fn mark_change_failure(state: &mut HostState, error: &anyhow::Error) {
    state.pairing_error = None;
    state.needs_refresh = true;
    state.note = error_note(error);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn destination(id: &str, generation: u64, state: &str, label: &str) -> PushDestinationInfo {
        PushDestinationInfo {
            destination_id: id.into(),
            generation,
            subscription_generation: None,
            state: state.into(),
            challenge_expires_at_ms: 10,
            dropped_jobs: 0,
            device_label: Some(label.into()),
            scope: None,
            kinds: None,
            enabled: None,
        }
    }

    fn registering() -> HostState {
        HostState {
            intent: Some(Intent {
                policy: PushEndpointPolicy {
                    allow_private_cidrs: Vec::new(),
                },
                replaces: None,
                expires_at_ms: 30_000,
            }),
            ..HostState::default()
        }
    }

    #[test]
    fn tap_refusal_shows_the_helper_diagnostic() {
        let refused = SessionRefused {
            message: "session startup failed".into(),
            helper_family: None,
        };
        let expected = refused.to_string();
        let error: anyhow::Error = refused.into();
        assert_eq!(tap_notice(&error).as_str(), expected);
        let unavailable = anyhow::anyhow!("notification session is retired");
        assert_eq!(tap_notice(&unavailable).as_str(), TAP_UNAVAILABLE);
    }

    #[test]
    fn late_endpoint_cannot_consume_registration_after_a_suspended_timer() {
        let mut state = registering();
        assert!(state.take_registration(30_001).is_none());
        assert!(state.intent.is_none());
        assert_eq!(state.pairing_error.as_deref(), Some(REGISTRATION_EXPIRED));
        assert!(state.take_registration(30_002).is_none());
        let mut timely = registering();
        assert!(timely.take_registration(29_999).is_some());
        assert!(timely.take_registration(29_999).is_none());
    }

    #[test]
    fn revoked_device_with_failed_refresh_replaces_the_old_pairing_failure() {
        let row = destination("ours", 2, "pending", "device");
        let selected = revision(&row);
        let mut state = HostState {
            destinations: vec![row],
            pairing_error: Some("Old provider rejection".into()),
            ..HostState::default()
        };
        state.apply_revoke(&selected, Ok(None));
        assert!(state.pairing_error.is_none());
        assert_eq!(state.destinations[0].state, "revoked");
        assert!(state.needs_refresh);
        assert!(state.note.contains("Host destination revoked"));
    }

    #[test]
    fn ambiguous_revoke_replaces_old_pairing_error_without_claiming_revocation() {
        let row = destination("ours", 2, "pending", "device");
        let selected = revision(&row);
        let mut state = HostState {
            destinations: vec![row],
            pairing_error: Some("Old provider rejection".into()),
            ..HostState::default()
        };
        state.apply_revoke(&selected, Err(PushHostError::Unknown.into()));
        assert!(state.pairing_error.is_none());
        assert_eq!(state.destinations[0].state, "pending");
        assert!(state.needs_refresh);
        assert_eq!(state.note, CHANGE_UNKNOWN);
    }

    #[test]
    fn pending_pairing_reports_only_its_exact_challenge_failure() {
        let row = destination("ours", 2, "pending", "device");
        let mut job = PushJobDiagnostic {
            job_id: "job".into(),
            destination_id: "ours".into(),
            generation: 1,
            kind: "challenge".into(),
            state: "rejected".into(),
            attempts: 1,
            result: Some("provider_http_507".into()),
        };
        assert!(
            pairing_error(
                std::slice::from_ref(&row),
                "device",
                std::slice::from_ref(&job),
                1
            )
            .is_none()
        );
        job.generation = 2;
        job.kind = "notification".into();
        assert!(
            pairing_error(
                std::slice::from_ref(&row),
                "device",
                std::slice::from_ref(&job),
                1
            )
            .is_none()
        );
        job.kind = "challenge".into();
        assert!(
            pairing_error(
                std::slice::from_ref(&row),
                "other",
                std::slice::from_ref(&job),
                1
            )
            .is_none()
        );
        let error = pairing_error(&[row], "device", &[job], 1).unwrap();
        assert!(error.contains("HTTP 507"));
        assert!(error.contains("revoke"));
    }

    #[test]
    fn accepted_challenge_waits_for_device_proof_but_never_past_expiry() {
        let row = destination("ours", 2, "pending", "device");
        let job = PushJobDiagnostic {
            job_id: "job".into(),
            destination_id: "ours".into(),
            generation: 2,
            kind: "challenge".into(),
            state: "accepted".into(),
            attempts: 1,
            result: None,
        };
        assert!(
            pairing_error(
                std::slice::from_ref(&row),
                "device",
                std::slice::from_ref(&job),
                9
            )
            .is_none()
        );
        assert_eq!(
            pairing_error(&[row], "device", &[job], 10).as_deref(),
            Some(PAIR_EXPIRED)
        );
        let expired = destination("ours", 2, "expired", "device");
        assert_eq!(
            pairing_error(std::slice::from_ref(&expired), "device", &[], 10).as_deref(),
            Some(PAIR_EXPIRED)
        );
        let active = destination("ours", 3, "active", "device");
        assert!(pairing_error(&[expired, active], "device", &[], 10).is_none());
    }

    #[test]
    fn proof_and_replacement_never_guess_between_this_devices_generations() {
        let mut rows = vec![
            destination("ours", 2, "pending", "device"),
            destination("ours", 1, "active", "device"),
            destination("foreign", 1, "active", "other"),
        ];
        assert_eq!(current(&rows, "device").unwrap().unwrap().generation, 1);
        assert_eq!(pending(&rows, "device").unwrap().generation, 2);
        rows.insert(0, destination("ours", 3, "pending", "device"));
        assert!(pending(&rows, "device").is_none());
        rows.push(destination("also-ours", 1, "active", "device"));
        assert!(current(&rows, "device").is_err());
    }

    #[test]
    fn interrupted_revoke_requires_exact_retained_proof_and_no_competing_device_enrollment() {
        use RevokeProof::*;
        let selected = revision(&destination("ours", 2, "active", "device"));
        let mut rows = vec![
            destination("ours", 1, "revoked", "device"),
            destination("ours", 2, "revoked", "different-label"),
            destination("foreign", 1, "active", "other"),
        ];
        assert_eq!(revoke_proof(&rows, "device", &selected), Unconfirmed);
        rows[1] = destination("ours", 2, "expired", "device");
        assert_eq!(revoke_proof(&rows, "device", &selected), StillRevocable);
        rows[1].state = "revoked".into();
        assert_eq!(revoke_proof(&rows, "device", &selected), RevokedExclusive);
        for state in ["active", "pending", "expired"] {
            rows.push(destination("also-ours", 3, state, "device"));
            assert_eq!(revoke_proof(&rows, "device", &selected), RevokedShared);
            rows.pop();
        }
    }

    #[test]
    fn filter_edits_keep_connector_proof_but_require_exact_administrative_revoke() {
        let original = destination("ours", 1, "revoked", "device");
        let mut current = destination("ours", 2, "active", "device");
        current.subscription_generation = Some(1);
        let proof = subscription_revision(&original);
        assert!(same_subscription(&current, &proof));
        assert!(!same_revision(&current, &proof));
        let admin = revision(&current);
        let mut rows = [original, current];
        assert_eq!(
            revoke_proof(&rows, "device", &proof),
            RevokeProof::RevokedShared
        );
        assert_eq!(
            revoke_proof(&rows, "device", &admin),
            RevokeProof::StillRevocable
        );
        rows[1].subscription_generation = None;
        assert!(!same_subscription(&rows[1], &proof));
    }

    #[test]
    fn private_provider_exceptions_are_explicit_and_bounded() {
        assert!(private_policy("").unwrap().allow_private_cidrs.is_empty());
        assert_eq!(
            private_policy("127.0.0.1/32, fd00::/8")
                .unwrap()
                .allow_private_cidrs,
            ["127.0.0.1/32", "fd00::/8"],
        );
        for invalid in [
            "localhost",
            "127.0.0.1/33",
            "fd00::/129",
            &"127.0.0.1/32 ".repeat(9),
        ] {
            assert!(private_policy(invalid).is_none());
        }
    }

    fn chat_tap(destination: Option<&str>) -> PushTap {
        PushTap {
            instance: "instance".into(),
            store_id: "store".into(),
            session_id: "session".into(),
            notification_id: "notification".into(),
            destination: destination.map(str::to_owned),
            workspace_id: Some("workspace".into()),
            channel_id: Some("channel".into()),
            message_id: Some("message".into()),
            sequence: Some(7),
        }
    }

    fn workspace_tap(destination: Option<&str>) -> PushTap {
        PushTap {
            instance: "instance".into(),
            store_id: "store".into(),
            session_id: "session".into(),
            notification_id: "notification".into(),
            destination: destination.map(str::to_owned),
            workspace_id: Some("workspace".into()),
            channel_id: None,
            message_id: None,
            sequence: None,
        }
    }

    #[test]
    fn tap_destination_must_match_the_verified_notification_route() {
        let chat = NotificationDestination::Chat {
            workspace_id: "workspace".into(),
            channel_id: bkpr_protocol::channels::ChannelId("channel".into()),
            message_id: bkpr_protocol::channels::MessageId("message".into()),
            sequence: 7,
        };
        assert!(tap_matches_destination(&chat_tap(Some("chat")), &chat));
        assert!(!tap_matches_destination(
            &workspace_tap(Some("workspace")),
            &chat
        ));
        assert!(!tap_matches_destination(&chat_tap(Some("unknown")), &chat));
        let legacy = PushTap {
            destination: None,
            workspace_id: None,
            channel_id: None,
            message_id: None,
            sequence: None,
            ..chat_tap(None)
        };
        assert!(tap_matches_destination(&legacy, &chat));
        let mut wrong = chat_tap(Some("chat"));
        wrong.message_id = Some("other".into());
        assert!(!tap_matches_destination(&wrong, &chat));
        let mut missing_fields = chat_tap(Some("chat"));
        missing_fields.channel_id = None;
        assert!(!tap_matches_destination(&missing_fields, &chat));

        let workspace = NotificationDestination::Workspace {
            workspace_id: Some("workspace".into()),
        };
        assert!(tap_matches_destination(
            &workspace_tap(Some("workspace")),
            &workspace
        ));
        assert!(!tap_matches_destination(
            &chat_tap(Some("chat")),
            &workspace
        ));
        let mut wrong = workspace_tap(Some("workspace"));
        wrong.workspace_id = Some("other".into());
        assert!(!tap_matches_destination(&wrong, &workspace));
        let mut chat_fields = workspace_tap(Some("workspace"));
        chat_fields.channel_id = Some("channel".into());
        assert!(!tap_matches_destination(&chat_fields, &workspace));

        let unavailable = NotificationDestination::Workspace { workspace_id: None };
        assert!(tap_matches_destination(
            &PushTap {
                workspace_id: None,
                ..workspace_tap(Some("workspace"))
            },
            &unavailable
        ));
        assert!(tap_matches_destination(&legacy, &workspace));
    }

    #[test]
    fn unverified_tap_instance_shows_the_honest_unavailable_notice() {
        use super::super::reconnect::tests::browser;
        let owner = browser();
        owner.view.set_manual_connection(true);
        owner.view.set_can_connect(true);
        owner.navigate_push(workspace_tap(Some("workspace")));
        assert_eq!(
            owner.view.get_notification_notice().as_str(),
            TAP_UNAVAILABLE
        );
    }

    #[test]
    fn tap_navigation_opens_workspace_or_chat_and_reports_missing_workspace() {
        use super::super::reconnect::tests::{browser, workspace_visit};
        let owner = browser();
        let (host, endpoint, panes) = workspace_visit(&owner);
        let sessions = vec![SessionEntry {
            name: panes.session.name.clone(),
            session_id: panes.session.session_id.clone(),
            running: true,
            daemon_id: Some(panes.session.daemon_id.clone()),
        }];
        // Cold start: no connected visit remains, but the verified catalog opens directly.
        owner.suspend();
        assert!(owner.page.get() == Page::Home);
        owner.open_notified_session(
            &host,
            endpoint.clone(),
            sessions.clone(),
            (*panes).clone(),
            NotificationDestination::Workspace {
                workspace_id: Some("workspace".into()),
            },
        );
        assert!(owner.page.get() == Page::Workspaces);
        assert_eq!(owner.view.get_locate_workspace().as_str(), "workspace");

        // Warm visit: chat destination selects the workspace and enters the target channel.
        let destination = NotificationDestination::Chat {
            workspace_id: "workspace".into(),
            channel_id: bkpr_protocol::channels::ChannelId("channel-target".into()),
            message_id: bkpr_protocol::channels::MessageId("message-target".into()),
            sequence: 12,
        };
        owner.open_notified_session(
            &host,
            endpoint.clone(),
            sessions.clone(),
            (*panes).clone(),
            destination,
        );
        {
            let remotes = owner.remotes.borrow();
            let catalog = remotes.selected().unwrap();
            assert_eq!(catalog.workspace, Some(0));
            let target = catalog.chat.target().expect("chat destination target");
            assert_eq!(target.channel_id, "channel-target");
            assert_eq!(target.message_id, "message-target");
            assert_eq!(target.sequence, 12);
        }
        assert!(matches!(
            owner.page.get(),
            Page::LoadingChannels | Page::History
        ));
        owner.suspend();
    }

    #[test]
    fn tap_navigation_reports_unavailable_workspace_honestly() {
        use super::super::reconnect::tests::{browser, workspace_visit};
        let owner = browser();
        let (host, endpoint, panes) = workspace_visit(&owner);
        let sessions = vec![SessionEntry {
            name: panes.session.name.clone(),
            session_id: panes.session.session_id.clone(),
            running: true,
            daemon_id: Some(panes.session.daemon_id.clone()),
        }];
        owner.open_notified_session(
            &host,
            endpoint.clone(),
            sessions.clone(),
            (*panes).clone(),
            NotificationDestination::Workspace {
                workspace_id: Some("missing-workspace".into()),
            },
        );
        assert!(
            owner
                .view
                .get_catalog_status()
                .as_str()
                .contains("no longer available")
        );
        owner.open_notified_session(
            &host,
            endpoint,
            sessions,
            (*panes).clone(),
            NotificationDestination::Chat {
                workspace_id: "missing-workspace".into(),
                channel_id: bkpr_protocol::channels::ChannelId("channel".into()),
                message_id: bkpr_protocol::channels::MessageId("message".into()),
                sequence: 1,
            },
        );
        assert_eq!(
            owner.view.get_notification_notice().as_str(),
            TAP_WORKSPACE_UNAVAILABLE
        );
    }
}
