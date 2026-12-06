use super::{Catalog, Page, PaneBrowser, reconnect::LoadEndpoint, rows};
use crate::{EndpointRequest, FiniteWork, PaneCatalog, SavedProfile, SessionEntry};
use anyhow::{Result, ensure};
use bkpr_foreground_transport::{
    HostPush, PushDestinationInfo, PushEndpointPolicy, PushHostError, PushRevision,
    PushSubscription, new_push_request_id, notification_catalog,
};
use bkpr_mobile_preview::{PushDestination, PushDistributor as DistributorRow, PushHost};
use slint::{Model, SharedString};
use std::{
    collections::HashMap,
    future::Future,
    rc::Rc,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

const TAP_UNAVAILABLE: &str = "Notification session is no longer available.";
const PAIR_WAITING: &str = "Waiting for encrypted confirmation…";
const CHANGE_UNKNOWN: &str = "Host change unconfirmed. View paired devices before trying again.";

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
pub struct PushTap {
    /// App-private connector instance; never an SSH endpoint.
    pub instance: String,
    /// Durable host notification store identity.
    pub store_id: String,
    /// Persistent logical session identity, resolved against the original runtime before navigation.
    pub session_id: String,
    /// Exact durable notification record identity.
    pub notification_id: String,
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
    /// Persist the exact proof after a verified receipt and remove its challenge material.
    fn mark_confirmed(&self, instance: &str, destination: &str, generation: u64) -> Result<()>;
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
    reconcile_proof: bool,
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
        if action.is_none() && status.as_deref() == Some("ready") {
            if let Some(row) = host.pending.filter(|row| {
                confirmed
                    .as_ref()
                    .is_none_or(|confirmed| !same_revision(row, confirmed))
            }) {
                if let Some(challenge) =
                    platform.challenge(&host.instance, &row.destination_id, row.generation)?
                    && challenge.expires_at_ms == row.challenge_expires_at_ms
                    && challenge.expires_at_ms > now_ms()
                    && (host.expected_subscription.is_none()
                        || platform.endpoint(&host.instance)?.as_ref()
                            == host.expected_subscription.as_deref())
                {
                    action = Some(LocalAction::Confirm(
                        host.id.clone(),
                        revision(&row),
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
        push.active = Some((activity, host));
        let result = FiniteWork::start(&mut push.worker, work, move |result| {
            if let Some(owner) = weak.upgrade() {
                owner.push.borrow_mut().active.take();
                complete(&owner, result);
                owner.publish_push();
                owner.advance_push();
            }
        });
        if result.is_err() {
            push.active.take();
            push.platform_error = true;
        }
        drop(push);
        self.publish_push();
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
                let state = push.hosts.get(target.id());
                local.push(LocalHost {
                    id: target.id().into(),
                    instance: target.instance.clone(),
                    endpoint: state.is_some_and(|s| s.intent.is_some()),
                    pending: state.filter(|s| !s.needs_refresh).and_then(|s| {
                        let label = target.device_label();
                        pending(&s.destinations, &label).or_else(|| {
                            if !s.reconcile_proof {
                                return None;
                            }
                            let mut active = own_rows(&s.destinations, &label)
                                .filter(|row| row.state == "active");
                            let row = active.next()?;
                            active.next().is_none().then(|| row.clone())
                        })
                    }),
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
        let host = id.to_owned();
        self.start_push(
            Activity::Read,
            Some(host.clone()),
            move || async move { host_push(target.endpoint().await?.as_ref()).list().await },
            move |owner, result| {
                let mut push = owner.push.borrow_mut();
                let state = push.hosts.entry(host).or_default();
                match result {
                    Ok(destinations) => {
                        state.destinations = destinations;
                        state.listed = true;
                        state.needs_refresh = false;
                        state.reconcile_proof = true;
                        state.note = "";
                        push.dirty = true;
                    }
                    Err(error) => state.note = error_note(&error),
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
                || push.hosts.get(id).is_some_and(|state| state.needs_refresh)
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
                    (Some(Intent { policy, replaces }), "Waiting for the distributor endpoint…")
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
            .and_then(|state| state.intent.take())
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
                host_push(target.endpoint().await?.as_ref())
                    .enroll(
                        new_push_request_id()?,
                        subscription,
                        intent.policy,
                        intent.replaces,
                        label,
                    )
                    .await
            },
            move |owner, result| {
                let mut push = owner.push.borrow_mut();
                let state = push.hosts.entry(host).or_default();
                match result {
                    Ok(receipt) => {
                        state.expected_subscription = Some(expected_subscription);
                        state.destinations.insert(
                            0,
                            PushDestinationInfo {
                                destination_id: receipt.destination_id,
                                generation: receipt.generation,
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
        self.push
            .borrow_mut()
            .hosts
            .entry(host.clone())
            .or_default()
            .reconcile_proof = false;
        let receipt_revision = target_revision.clone();
        self.start_push(Activity::Confirm, Some(host.clone()), move || async move {
            host_push(target.endpoint().await?.as_ref()).confirm(target_revision.clone(), nonce).await?;
            Ok(platform.mark_confirmed(&target.instance, &target_revision.destination_id, target_revision.generation).is_ok())
        }, move |owner, result| {
            let mut push = owner.push.borrow_mut();
            let state = push.hosts.entry(host).or_default();
            match result {
                Ok(local) => {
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
        if self.page.get() != Page::Settings {
            return;
        }
        let Some(target) = self.push_target(id) else {
            return;
        };
        let (platform, unregister) = {
            let push = self.push.borrow();
            let Some(state) = push.hosts.get(id).filter(|state| !state.needs_refresh) else {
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
        let host = id.to_owned();
        let receipt_revision = selected.clone();
        self.start_push(Activity::Revoke, Some(host.clone()), move || async move {
            let endpoint = target.endpoint().await?;
            let connection = host_push(&endpoint);
            connection.revoke(selected).await?;
            let fresh = connection.list().await.ok();
            let local = if unregister {
                fresh.as_ref().map(|fresh| {
                    if own_rows(fresh, &target.device_label()).any(|row| matches!(row.state.as_str(), "active" | "pending")) {
                        true
                    } else {
                        platform.unregister(&target.instance).is_ok()
                    }
                })
            } else {
                Some(true)
            };
            Ok((fresh, local))
        }, move |owner, result| {
            let mut push = owner.push.borrow_mut();
            let state = push.hosts.entry(host).or_default();
            match result {
                Ok((fresh, local)) => {
                    if let Some(fresh) = fresh {
                        state.destinations = fresh;
                    } else {
                        if let Some(row) = state.destinations.iter_mut().find(|row| same_revision(row, &receipt_revision)) {
                            row.state = "revoked".into();
                        }
                        state.needs_refresh = true;
                    }
                    state.note = match local {
                        Some(true) => "Destination revoked. Already dispatched notifications cannot be recalled.",
                        _ => "Host destination revoked; local distributor unregister was not confirmed. View paired devices.",
                    };
                    push.dirty = true;
                }
                Err(error) => mark_change_failure(state, &error),
            }
        });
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
                    own_rows(&s.destinations, &label).any(|row| row.state == "active" && same_revision(row, rev))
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
                Some(state) if !state.note.is_empty() => state.note,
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
                pairing: working.is_some() || state.is_some_and(|s| !s.needs_refresh && (s.intent.is_some() || has_pending)),
                pair_label: if state.is_some_and(|s| s.intent.is_some()) {
                    "Retry pairing"
                } else if has_active { "Re-pair notifications" } else { "Pair notifications" }.into(),
                can_pair: push.allowed && !push.distributors.is_empty() && !has_pending
                    && !state.is_some_and(|s| s.needs_refresh),
                destinations: rows(state.into_iter().flat_map(|state| state.destinations.iter().map(|row| {
                    let device = if row.device_label.as_deref() == Some(label.as_str()) {
                        "This Android device"
                    } else { row.device_label.as_deref().unwrap_or("Unnamed device") };
                    PushDestination {
                        id: row.destination_id.as_str().into(),
                        generation: row.generation.to_string().into(),
                        label: device.into(),
                        state: if row.enabled == Some(false) && row.state == "active" { "active (muted)" } else { row.state.as_str() }.into(),
                        revocable: !state.needs_refresh && revocable(row),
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
        self.start_push(
            Activity::Tap,
            Some(host),
            move || async move {
                ensure!(
                    platform.registration_status(&tap.instance)?.as_deref() == Some("ready"),
                    "notification device registration is unavailable"
                );
                let confirmed = platform
                    .confirmed_destination(&tap.instance)?
                    .ok_or_else(|| anyhow::anyhow!("notification pairing is not confirmed"))?;
                let endpoint = target.endpoint().await?;
                let (sessions, panes, workspace) = notification_catalog(
                    host_push(&endpoint),
                    &target.device_label(),
                    &confirmed,
                    &tap.store_id,
                    &tap.session_id,
                    &tap.notification_id,
                )
                .await?;
                ensure!(
                    platform.confirmed_destination(&tap.instance)?.as_ref() == Some(&confirmed),
                    "notification pairing changed"
                );
                Ok((endpoint, sessions, panes, workspace))
            },
            move |owner, result| {
                if owner.page.get() == Page::Home && owner.push_available() {
                    match result {
                        Ok((endpoint, sessions, panes, workspace)) => owner.open_notified_session(
                            &receipt_host,
                            endpoint,
                            sessions,
                            panes,
                            workspace,
                        ),
                        Err(_) => owner.view.set_notification_notice(TAP_UNAVAILABLE.into()),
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
        &self,
        host: &str,
        endpoint: Arc<EndpointRequest>,
        sessions: Vec<SessionEntry>,
        panes: PaneCatalog,
        workspace: Option<String>,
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
        if let Some(index) = catalog.visit_index(&panes.session.session_id) {
            let visit = catalog
                .visits
                .remove(index)
                .expect("located workspace visit");
            self.publish_overview(&visit);
            self.view.set_workspace_scroll(visit.scroll);
            catalog.select_panes(Some(visit.panes.clone()));
            catalog.visits.push_front(visit);
        } else {
            self.clear_overview();
        }
        self.view.set_catalog_sessions(catalog.row.sessions.clone());
        remotes.selected = Some(host.into());
        drop(remotes);
        drop(connections);
        self.publish_remotes();
        self.view.set_notification_notice("".into());
        self.show(Page::FindingPanes);
        self.apply_workspaces(
            panes,
            workspace
                .as_deref()
                .map_or_else(SharedString::default, Into::into),
            false,
        );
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
            state: state.into(),
            challenge_expires_at_ms: 10,
            dropped_jobs: 0,
            device_label: Some(label.into()),
            scope: None,
            kinds: None,
            enabled: None,
        }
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
}
