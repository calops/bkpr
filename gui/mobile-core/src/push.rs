//! UnifiedPush pairing, revocation and notification taps, without a UI toolkit.
//!
//! [`Notifications`] owns the pairing state of every saved host. It never performs I/O: intents
//! return a [`Job`] that the front end runs off its UI thread, and hands the [`Completion`] back.
//! A paused or superseded job's completion is ignored; an interrupted host change is reported
//! as unconfirmed rather than retried.

use anyhow::{Result, ensure};
use bkpr_foreground_transport::{
    Endpoint, HostPush, NotificationDestination, PaneCatalog, PushDestinationInfo,
    PushEndpointPolicy, PushHostError, PushJobDiagnostic, PushRevision, PushSubscription,
    SavedProfile, SessionEntry, SessionRefused, new_push_request_id, notification_catalog,
};
use serde::Deserialize;
use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// How long to wait before calling [`Notifications::poll_pairing`] again.
pub const PAIRING_POLL: Duration = Duration::from_secs(5);
/// The tapped session, host or pairing can no longer be verified.
pub const TAP_UNAVAILABLE: &str = "Notification session is no longer available.";
/// The verified notification names another destination than the tapped alert.
pub const TAP_DESTINATION_MISMATCH: &str = "Notification destination is no longer available.";
/// The notification's workspace closed since.
pub const TAP_WORKSPACE_UNAVAILABLE: &str = "Notification workspace is no longer available.";
/// The tap would discard an unsaved host profile.
pub const TAP_WHILE_EDITING: &str = "Finish editing the host and tap the notification again.";
/// Shown while a tap is verified against its host.
pub const TAP_OPENING: &str = "Opening notification session…";

fn tap_notice(error: &anyhow::Error) -> String {
    error
        .downcast_ref::<SessionRefused>()
        .map_or_else(|| TAP_UNAVAILABLE.into(), |refused| refused.to_string())
}
const PROOF_NOT_SAVED: &str =
    "Host proof accepted; device confirmation was not saved. View paired devices.";
const PAIR_WAITING: &str = "Waiting for encrypted confirmation…";
const CHANGE_UNKNOWN: &str = "Host change unconfirmed. View paired devices before trying again.";
const PAIR_EXPIRED: &str = "Pairing expired without encrypted confirmation. View paired devices and revoke the pending device before retrying.";
const REGISTRATION_EXPIRED: &str =
    "Distributor did not provide an endpoint. Check its connection and retry pairing.";
const REVOKED: &str = "Destination revoked. Already dispatched notifications cannot be recalled.";

/// Width and height of a distributor icon in pixels.
pub const DISTRIBUTOR_ICON: u32 = 64;

/// One installed UnifiedPush distributor offered in the device's settings.
#[derive(Clone, Debug, PartialEq)]
pub struct PushDistributor {
    /// Opaque Android package identifier selected by the user.
    pub id: String,
    /// Human-readable Android application label.
    pub label: String,
    /// Full-color launcher artwork, [`DISTRIBUTOR_ICON`] pixels square in premultiplied RGBA.
    pub icon: Option<Vec<u8>>,
}

/// Locally decrypted proof for one exact pending host generation.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushChallenge {
    /// Secret nonce received only through the encrypted transport.
    pub nonce: String,
    /// Host-issued proof deadline, checked against the trusted management receipt.
    pub expires_at_ms: u64,
}

/// Minimal reference received on an actual Android notification tap.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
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
    #[serde(default)]
    pub destination: Option<String>,
    /// Owning workspace identity carried by the notification payload.
    #[serde(default)]
    pub workspace_id: Option<String>,
    /// Owning channel identity for a chat notification.
    #[serde(default)]
    pub channel_id: Option<String>,
    /// Original committed message identity for a chat notification.
    #[serde(default)]
    pub message_id: Option<String>,
    /// Original committed message sequence for a chat notification.
    #[serde(default, rename = "message_sequence")]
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

/// Resolves a saved profile to its endpoint while the device credential is unchanged. Blocks.
pub type LoadEndpoint = dyn Fn(SavedProfile, &str) -> Result<Endpoint> + Send + Sync;

/// One saved host that this device may pair with.
#[derive(Clone)]
pub struct Target {
    profile: SavedProfile,
    credential: String,
    load: Arc<LoadEndpoint>,
    instance: String,
}

impl Target {
    /// A pairing target for `profile` under the device key with fingerprint `credential`.
    pub fn new(profile: SavedProfile, credential: String, load: Arc<LoadEndpoint>) -> Self {
        let instance = profile.notification_instance(&credential);
        Self {
            profile,
            credential,
            load,
            instance,
        }
    }

    /// Saved profile ID.
    pub fn id(&self) -> &str {
        self.profile.id()
    }

    fn device_label(&self) -> String {
        format!("Bkpr Android {}", self.instance)
    }

    async fn endpoint(&self) -> Result<Arc<Endpoint>> {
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

fn host_push(endpoint: &Endpoint) -> HostPush<'_> {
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

type Apply = Box<dyn FnOnce(&mut Notifications, &mut Next) + Send>;
type Work = Pin<Box<dyn Future<Output = Apply>>>;

/// Host or connector work to run off the UI thread, at most one at a time.
pub struct Job {
    id: u64,
    run: Box<dyn FnOnce() -> Work + Send>,
}

impl Job {
    /// Perform the work. It calls the blocking [`PushPlatform`], so give it a thread of its own.
    pub async fn run(self) -> Completion {
        Completion {
            id: self.id,
            apply: (self.run)().await,
        }
    }
}

/// The result of one [`Job`], for [`Notifications::complete`].
pub struct Completion {
    id: u64,
    apply: Apply,
}

/// What the front end must do after a completed job.
#[derive(Default)]
pub struct Next {
    /// Follow-up work to start now.
    pub job: Option<Job>,
    /// An alert the user tapped. Leave the current page, then call [`Notifications::open_tap`].
    pub tap: Option<PushTap>,
    /// The outcome of [`Notifications::open_tap`]: a verified visit, or why there is none.
    pub visit: Option<Result<Visit, String>>,
}

/// The verified session a tapped alert belongs to.
pub struct Visit {
    /// Saved host ID.
    pub host: String,
    /// The endpoint the session was verified on.
    pub endpoint: Arc<Endpoint>,
    /// Sessions of that host.
    pub sessions: Vec<SessionEntry>,
    /// The notification's session and its workspaces.
    pub panes: PaneCatalog,
    /// Where in the session the notification points.
    pub destination: NotificationDestination,
}

/// The notification section's current text and controls.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PushView {
    /// Whether this device has a push connector at all.
    pub supported: bool,
    /// Whether a job is running; controls are disabled meanwhile.
    pub busy: bool,
    /// Whether [`Self::hosts`] reflects loaded profiles and a connector snapshot.
    pub hosts_ready: bool,
    /// Whether to offer the notification permission prompt.
    pub permission_needed: bool,
    /// Device-wide state, empty when nothing needs attention.
    pub status: &'static str,
    /// Saved hosts that may be paired.
    pub hosts: Vec<PushHostRow>,
}

/// One saved host in the notification section.
#[derive(Clone, Debug, PartialEq)]
pub struct PushHostRow {
    /// Saved profile ID.
    pub id: String,
    /// `user@address`.
    pub label: String,
    /// Pairing state or the latest failure.
    pub status: String,
    /// Whether the host's paired devices were read.
    pub show_devices: bool,
    /// Whether pairing is in progress.
    pub pairing: bool,
    /// Label of the pairing button.
    pub pair_label: &'static str,
    /// Whether a new pairing may start.
    pub can_pair: bool,
    /// The host's paired devices.
    pub destinations: Vec<PushDestinationRow>,
}

/// One paired device of a host.
#[derive(Clone, Debug, PartialEq)]
pub struct PushDestinationRow {
    /// Destination ID.
    pub id: String,
    /// Exact generation, required to revoke it.
    pub generation: u64,
    /// Device name.
    pub label: String,
    /// Host-reported state.
    pub state: String,
    /// Whether the user may revoke it.
    pub revocable: bool,
}

/// Pairing state for every saved host, and the single job in flight.
#[derive(Default)]
pub struct Notifications {
    platform: Option<Arc<dyn PushPlatform>>,
    targets: Option<Vec<Target>>,
    available: bool,
    serial: u64,
    active: Option<(Activity, Option<String>)>,
    hosts: HashMap<String, HostState>,
    distributors: Arc<[PushDistributor]>,
    allowed: bool,
    platform_ready: bool,
    platform_error: bool,
    dirty: bool,
    retired: Vec<String>,
    retire_candidates: HashMap<String, String>,
}

impl Notifications {
    /// Attach the device connector without registering an endpoint or requesting permission.
    pub fn configure(&mut self, platform: Arc<dyn PushPlatform>) {
        self.platform = Some(platform);
        self.dirty = true;
    }

    /// Whether a connector is attached.
    pub fn supported(&self) -> bool {
        self.platform.is_some()
    }

    /// Set whether the app is in the foreground and may contact hosts.
    pub fn set_available(&mut self, available: bool) {
        self.available = available;
    }

    /// Replace the pairable hosts, or `None` while profiles or the device key are not loaded.
    pub fn set_targets(&mut self, targets: Option<Vec<Target>>) {
        self.targets = targets;
    }

    /// Installed distributors from the latest snapshot; the same allocation until it changes.
    pub fn distributors(&self) -> &Arc<[PushDistributor]> {
        &self.distributors
    }

    /// Read the connector again on the next [`Self::advance`].
    pub fn changed(&mut self) {
        self.dirty = true;
    }

    fn target(&self, id: &str) -> Option<Target> {
        self.targets
            .iter()
            .flatten()
            .find(|target| target.id() == id)
            .cloned()
    }

    fn start<T: Send + 'static, F: Future<Output = Result<T>> + 'static>(
        &mut self,
        activity: Activity,
        host: Option<String>,
        work: impl FnOnce() -> F + Send + 'static,
        complete: impl FnOnce(&mut Self, Result<T>, &mut Next) + Send + 'static,
    ) -> Option<Job> {
        if !self.available || self.active.is_some() {
            return None;
        }
        if activity.mutation()
            && let Some(state) = host.as_ref().and_then(|host| self.hosts.get_mut(host))
        {
            state.pairing_error = None;
        }
        self.active = Some((activity, host));
        self.serial += 1;
        Some(Job {
            id: self.serial,
            run: Box::new(move || {
                let work = work();
                Box::pin(async move {
                    let result = work.await;
                    Box::new(move |owner: &mut Self, next: &mut Next| complete(owner, result, next))
                        as Apply
                })
            }),
        })
    }

    /// Apply a finished job. A completion whose job was paused or superseded changes nothing.
    pub fn complete(&mut self, completion: Completion) -> Next {
        let mut next = Next::default();
        if completion.id != self.serial || self.active.is_none() {
            return next;
        }
        self.active = None;
        (completion.apply)(self, &mut next);
        if next.job.is_none() && next.tap.is_none() {
            next.job = self.advance();
        }
        next
    }

    /// The running job could not be performed at all.
    pub fn abandon(&mut self) {
        self.active = None;
        self.platform_error = true;
    }

    /// Read the connector if it changed and nothing else runs.
    pub fn advance(&mut self) -> Option<Job> {
        if !self.available || self.active.is_some() || !self.dirty {
            return None;
        }
        let platform = self.platform.clone()?;
        self.dirty = false;
        let mut local = Vec::new();
        for target in self.targets.iter().flatten() {
            let state = self.hosts.get_mut(target.id()).map(|state| {
                state.expire_registration(now_ms());
                &*state
            });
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
        let retired = std::mem::take(&mut self.retired);
        let take_tap = self.targets.is_some();
        self.start(
            Activity::Snapshot,
            None,
            move || async move { local_snapshot(platform.as_ref(), local, take_tap, retired) },
            Self::apply_snapshot,
        )
    }

    fn apply_snapshot(&mut self, result: Result<Snapshot>, next: &mut Next) {
        let Ok(snapshot) = result else {
            self.platform_error = true;
            return;
        };
        self.platform_ready = true;
        self.platform_error = snapshot.cleanup_failed;
        if *self.distributors != *snapshot.distributors {
            self.distributors = snapshot.distributors.into();
        }
        self.allowed = snapshot.allowed;
        for entry in snapshot.registrations {
            let state = self.hosts.entry(entry.host).or_default();
            state.confirmed = entry.confirmed;
            state.revoke_pending = entry.revoke_pending;
            if state.intent.is_some()
                && matches!(
                    entry.status.as_deref(),
                    Some("failed" | "removed" | "unavailable")
                )
            {
                state.intent = None;
                state.note = "Distributor registration failed. Check the distributor and choose Pair notifications again.";
            }
            state.registration = entry.status;
        }
        match snapshot.action {
            Some(LocalAction::Enroll(id, endpoint)) => next.job = self.enroll(&id, endpoint),
            Some(LocalAction::Confirm(id, revision, nonce)) => {
                next.job = self.confirm(&id, revision, nonce);
            }
            None => next.tap = snapshot.tap,
        }
    }

    /// Ask Android for notification permission.
    pub fn request_permission(&mut self) -> Option<Job> {
        let platform = self.platform.clone()?;
        self.start(
            Activity::Read,
            None,
            move || async move { platform.request_permission() },
            |owner, result, _| {
                owner.platform_error = result.is_err();
                owner.dirty = result.is_ok();
            },
        )
    }

    /// Read a host's paired devices and reconcile this device's proof with them.
    pub fn list(&mut self, id: &str) -> Option<Job> {
        let target = self.target(id)?;
        let platform = self.platform.clone()?;
        let expected_subscription = self
            .hosts
            .get(id)
            .and_then(|state| state.expected_subscription.clone());
        let host = id.to_owned();
        self.start(
            Activity::Read,
            Some(host.clone()),
            move || async move {
                let endpoint = target.endpoint().await?;
                let connection = host_push(&endpoint);
                let destinations = connection.list().await?;
                let label = target.device_label();
                let diagnostics =
                    if own_rows(&destinations, &label).any(|row| row.state == "pending") {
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
                    cleanup.note = PROOF_NOT_SAVED;
                }
                Ok((destinations, cleanup, failure))
            },
            move |owner, result, _| {
                let state = owner.hosts.entry(host).or_default();
                match result {
                    Ok((destinations, cleanup, failure)) => {
                        state.pairing_error = failure;
                        state.destinations = destinations;
                        state.listed = true;
                        state.needs_refresh = false;
                        state.revoke_pending = cleanup.pending;
                        state.note = cleanup.note;
                        owner.dirty = true;
                    }
                    Err(error) => {
                        state.note = error_note(&error);
                        state.pairing_error = Some(error_note(&error).into());
                    }
                }
            },
        )
    }

    /// Pair this device with a host through the chosen distributor. `cidrs` lists private
    /// address ranges the host may deliver to, separated by commas or spaces.
    pub fn pair(&mut self, id: &str, distributor: &str, cidrs: &str) -> Option<Job> {
        let target = self.target(id)?;
        if !self.allowed
            || !self.distributors.iter().any(|d| d.id == distributor)
            || self
                .hosts
                .get(id)
                .is_some_and(|state| state.needs_refresh || state.revoke_pending)
        {
            return None;
        }
        let platform = self.platform.clone()?;
        let Some(policy) = private_policy(cidrs) else {
            self.hosts.entry(id.into()).or_default().note =
                "Enter up to eight private CIDRs, separated by commas or spaces.";
            return None;
        };
        let host = id.to_owned();
        let distributor = distributor.to_owned();
        self.start(
            Activity::Register,
            Some(host.clone()),
            move || async move {
                ensure!(
                    platform.pending_revoke(&target.instance)?.is_none(),
                    "local revoke awaits a fresh list"
                );
                let endpoint = target.endpoint().await?;
                let connection = host_push(&endpoint);
                let destinations = connection.list().await?;
                let label = target.device_label();
                if own_rows(&destinations, &label).any(|row| row.state == "pending") {
                    return Ok((destinations, None, PAIR_WAITING));
                }
                let Ok(replaces) = current(&destinations, &label) else {
                    return Ok((
                        destinations,
                        None,
                        "This device has multiple destinations. Revoke the unwanted rows before pairing.",
                    ));
                };
                let vapid = connection.public_key().await?;
                if platform
                    .register(&target.instance, &distributor, &vapid)
                    .is_err()
                {
                    return Ok((
                        destinations,
                        None,
                        "Could not register this distributor. Use the same distributor for other paired hosts or revoke them before switching.",
                    ));
                }
                let intent = Intent {
                    policy,
                    replaces,
                    expires_at_ms: now_ms().saturating_add(30_000),
                };
                Ok((
                    destinations,
                    Some(intent),
                    "Waiting for the distributor endpoint…",
                ))
            },
            move |owner, result, _| {
                let state = owner.hosts.entry(host).or_default();
                match result {
                    Ok((destinations, intent, note)) => {
                        state.destinations = destinations;
                        state.intent = intent;
                        state.pairing_error = None;
                        state.note = note;
                        owner.dirty = true;
                    }
                    Err(error) => state.note = error_note(&error),
                }
            },
        )
    }

    fn enroll(&mut self, id: &str, subscription: PushSubscription) -> Option<Job> {
        let target = self.target(id)?;
        let intent = self.hosts.get_mut(id)?.take_registration(now_ms())?;
        let host = id.to_owned();
        let label = target.device_label();
        let pending_label = label.clone();
        let expected_subscription = Arc::new(subscription.clone());
        self.start(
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
            move |owner, result, _| {
                let state = owner.hosts.entry(host).or_default();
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
                        owner.dirty = true;
                    }
                    Ok(None) => state.pairing_error = Some(REGISTRATION_EXPIRED.into()),
                    Err(error) => mark_change_failure(state, &error),
                }
            },
        )
    }

    fn confirm(&mut self, id: &str, selected: PushRevision, nonce: String) -> Option<Job> {
        let target = self.target(id)?;
        let platform = self.platform.clone()?;
        if self.hosts.get(id).is_some_and(|state| state.revoke_pending) {
            return None;
        }
        let host = id.to_owned();
        let confirmed = selected.clone();
        self.start(
            Activity::Confirm,
            Some(host.clone()),
            move || async move {
                host_push(target.endpoint().await?.as_ref())
                    .confirm(selected.clone(), nonce.clone())
                    .await?;
                Ok(platform
                    .mark_confirmed(&target.instance, &selected, &nonce)
                    .is_ok())
            },
            move |owner, result, _| {
                let state = owner.hosts.entry(host).or_default();
                match result {
                    Ok(saved) => {
                        state.pairing_error = None;
                        for row in &mut state.destinations {
                            if same_revision(row, &confirmed) {
                                row.state = "active".into();
                            } else if row.destination_id == confirmed.destination_id
                                && matches!(row.state.as_str(), "active" | "pending")
                            {
                                row.state = "revoked".into();
                            }
                        }
                        state.expected_subscription = None;
                        if saved {
                            state.confirmed = Some(confirmed);
                            state.note = "";
                        } else {
                            state.note = PROOF_NOT_SAVED;
                        }
                        owner.dirty = true;
                    }
                    Err(error) => mark_change_failure(state, &error),
                }
            },
        )
    }

    /// Revoke one exact paired device, then unregister it locally if it was this one.
    pub fn revoke(&mut self, id: &str, destination: &str, generation: u64) -> Option<Job> {
        if !self.available || self.active.is_some() {
            return None;
        }
        let target = self.target(id)?;
        let platform = self.platform.clone()?;
        let selected = PushRevision {
            destination_id: destination.into(),
            generation,
        };
        let state = self
            .hosts
            .get_mut(id)
            .filter(|state| !state.needs_refresh && !state.revoke_pending)?;
        let row = state
            .destinations
            .iter()
            .find(|row| same_revision(row, &selected) && revocable(row))?;
        let own = row.device_label.as_deref() == Some(target.device_label().as_str());
        if own {
            state.intent = None;
        }
        let host = id.to_owned();
        let revoked = selected.clone();
        self.start(
            Activity::Revoke,
            Some(host.clone()),
            move || async move {
                let endpoint = target.endpoint().await?;
                let connection = host_push(&endpoint);
                if own {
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
            move |owner, result, _| {
                owner
                    .hosts
                    .entry(host)
                    .or_default()
                    .apply_revoke(&revoked, result);
                owner.dirty = true;
            },
        )
    }

    /// Verify a tapped alert against its paired host. `None` means it cannot be verified; the
    /// notice is then [`TAP_UNAVAILABLE`].
    pub fn open_tap(&mut self, tap: PushTap) -> Option<Job> {
        let target = self
            .targets
            .iter()
            .flatten()
            .find(|target| target.instance == tap.instance)?
            .clone();
        let platform = self.platform.clone()?;
        let host = target.id().to_owned();
        let lookup = tap.clone();
        self.start(
            Activity::Tap,
            Some(host.clone()),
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
            move |_, result, next| {
                next.visit = Some(match result {
                    Ok((endpoint, sessions, panes, destination))
                        if tap_matches_destination(&tap, &destination) =>
                    {
                        Ok(Visit {
                            host,
                            endpoint,
                            sessions,
                            panes,
                            destination,
                        })
                    }
                    Ok(_) => Err(TAP_DESTINATION_MISMATCH.into()),
                    Err(error) => Err(tap_notice(&error)),
                });
            },
        )
    }

    /// Whether a tapped alert is being verified.
    pub fn opening_tap(&self) -> bool {
        matches!(self.active, Some((Activity::Tap, _)))
    }

    /// The host whose pairing should be checked again after [`PAIRING_POLL`], if any.
    pub fn pairing_host(&self) -> Option<&str> {
        if !self.available || self.active.is_some() {
            return None;
        }
        self.targets
            .iter()
            .flatten()
            .filter_map(|target| Some((target, self.hosts.get(target.id())?)))
            .filter(|(target, state)| {
                !state.needs_refresh
                    && !state.revoke_pending
                    && state.pairing_error.is_none()
                    && (state.intent.is_some()
                        || own_rows(&state.destinations, &target.device_label())
                            .any(|row| row.state == "pending"))
            })
            .min_by_key(|(_, state)| state.checked_at_ms)
            .map(|(target, _)| target.id())
    }

    /// Check a pairing in progress: expire a silent distributor, or read the host again.
    pub fn poll_pairing(&mut self, id: &str) -> Option<Job> {
        let state = self.hosts.get_mut(id)?;
        state.checked_at_ms = now_ms();
        if state.intent.is_some() {
            state.expire_registration(now_ms());
            return None;
        }
        self.list(id)
    }

    /// Stop waiting for the running job, such as when the app leaves the foreground. An admitted
    /// host change is then unconfirmed. Returns whether a tapped alert was being verified.
    pub fn pause(&mut self) -> bool {
        let tapped = self.opening_tap();
        self.interrupt(None);
        self.dirty = true;
        tapped
    }

    /// Withdraw the running job; `forgotten` names a host whose state is about to be dropped.
    fn interrupt(&mut self, forgotten: Option<&str>) {
        if let Some((activity, Some(host))) = self.active.take()
            && activity.mutation()
            && forgotten != Some(host.as_str())
        {
            let state = self.hosts.entry(host).or_default();
            state.note = CHANGE_UNKNOWN;
            state.needs_refresh = true;
        }
    }

    /// Forget a host whose profile is being changed or removed. Its connector registration is
    /// retired by [`Self::profiles_changed`] unless the same enrollment remains.
    pub fn invalidate_host(&mut self, id: &str) {
        let Some(target) = self.target(id) else {
            if self.platform.is_some() {
                self.interrupt(Some(id));
                self.hosts.remove(id);
                self.dirty = true;
            }
            return;
        };
        if self.platform.is_none() {
            return;
        }
        self.interrupt(Some(id));
        self.hosts.remove(id);
        self.dirty = true;
        self.retire_candidates.insert(id.into(), target.instance);
    }

    /// Adopt the saved profiles after a change; call after [`Self::set_targets`].
    pub fn profiles_changed(&mut self) {
        if let Some(targets) = &self.targets {
            let gone: Vec<_> = std::mem::take(&mut self.retire_candidates)
                .into_iter()
                .filter(|(host, instance)| {
                    !targets
                        .iter()
                        .any(|target| target.id() == host && target.instance == *instance)
                })
                .map(|(_, instance)| instance)
                .collect();
            for instance in gone {
                self.retire(instance);
            }
        }
        self.dirty = true;
    }

    /// Forget every host paired under the previous device key.
    pub fn invalidate_identity(&mut self, previous: Vec<Target>) {
        if self.platform.is_none() {
            return;
        }
        self.interrupt(None);
        self.hosts.clear();
        self.dirty = true;
        for target in previous {
            self.retire(target.instance);
        }
    }

    fn retire(&mut self, instance: String) {
        if self.platform.is_some() && self.retired.len() < 32 && !self.retired.contains(&instance) {
            self.retired.push(instance);
        }
    }

    /// The notification section to present.
    pub fn view(&self) -> PushView {
        if self.platform.is_none() {
            return PushView::default();
        }
        let status = if self.platform_error {
            "Android notification settings are not fully available."
        } else if !self.platform_ready {
            "Checking Android notification settings…"
        } else if self.distributors.is_empty() {
            "No UnifiedPush distributor installed. Install and configure one before pairing."
        } else if !self.allowed {
            "Android notification permission is required before pairing."
        } else if self.targets.is_none() {
            "Load the saved SSH profile and authorize this device key in Manage sessions first."
        } else {
            ""
        };
        PushView {
            supported: true,
            busy: self.active.is_some(),
            hosts_ready: self.targets.is_some() && self.platform_ready,
            permission_needed: self.platform_ready
                && !self.allowed
                && !self.distributors.is_empty(),
            status,
            hosts: self
                .targets
                .iter()
                .flatten()
                .map(|target| self.host_row(target))
                .collect(),
        }
    }

    fn host_row(&self, target: &Target) -> PushHostRow {
        let default = HostState::default();
        let state = self.hosts.get(target.id()).unwrap_or(&default);
        let label = target.device_label();
        let own =
            |wanted: &str| own_rows(&state.destinations, &label).any(|row| row.state == wanted);
        let (has_active, has_pending) = (own("active"), own("pending"));
        let registration = state.registration.as_deref();
        let confirmed = registration == Some("ready")
            && state.confirmed.as_ref().is_some_and(|proof| {
                own_rows(&state.destinations, &label)
                    .any(|row| row.state == "active" && same_subscription(row, proof))
            });
        let working = match &self.active {
            Some((activity, Some(host))) if host == target.id() => match activity {
                Activity::Register => Some("Connecting to the host and distributor…"),
                Activity::Enroll => Some("Registering this device with the host…"),
                Activity::Confirm => Some("Confirming this device…"),
                _ => None,
            },
            _ => None,
        };
        let status = if let Some(working) = working {
            working
        } else if let Some(error) = &state.pairing_error {
            error
        } else if !state.note.is_empty() {
            state.note
        } else if state.revoke_pending {
            "View paired devices to verify the interrupted revocation."
        } else if matches!(registration, Some("removed" | "failed" | "unavailable")) {
            "Distributor unavailable. Re-pair after restoring the distributor."
        } else if has_pending {
            PAIR_WAITING
        } else if confirmed {
            "Notifications paired."
        } else if has_active {
            "Host destination is active, but device proof has not been verified."
        } else if registration == Some("ready") && state.destinations.is_empty() {
            "Distributor registered. View paired devices to verify or complete pairing."
        } else {
            "Pair this phone for alerts, or view paired devices to check or revoke an existing pairing."
        };
        let profile = target.profile.profile();
        PushHostRow {
            id: target.id().into(),
            label: format!("{}@{}", profile.username(), profile.address()),
            status: status.into(),
            show_devices: state.listed || !state.destinations.is_empty(),
            pairing: working.is_some()
                || (!state.needs_refresh
                    && state.pairing_error.is_none()
                    && (state.intent.is_some() || has_pending)),
            pair_label: if state.intent.is_some() {
                "Retry pairing"
            } else if has_active {
                "Re-pair notifications"
            } else {
                "Pair notifications"
            },
            can_pair: self.allowed
                && !self.distributors.is_empty()
                && !has_pending
                && !state.needs_refresh
                && !state.revoke_pending,
            destinations: state
                .destinations
                .iter()
                .map(|row| PushDestinationRow {
                    id: row.destination_id.clone(),
                    generation: row.generation,
                    label: if row.device_label.as_deref() == Some(label.as_str()) {
                        "This Android device".into()
                    } else {
                        row.device_label
                            .clone()
                            .unwrap_or_else(|| "Unnamed device".into())
                    },
                    state: if row.enabled == Some(false) && row.state == "active" {
                        "active (muted)".into()
                    } else {
                        row.state.clone()
                    },
                    revocable: !state.needs_refresh && !state.revoke_pending && revocable(row),
                })
                .collect(),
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
}
