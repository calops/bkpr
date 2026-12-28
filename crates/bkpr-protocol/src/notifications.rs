//! Host-owned semantic notification records, scoped policy and resumable queries.
use crate::channels::{ChannelId, MessageId};
use crate::{HarnessKind, ProcessIdentity, SessionInfo};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

/// Maximum UTF-8 bytes in a notification identity or selector.
pub const MAX_NOTIFICATION_ID_BYTES: usize = 256;
/// Maximum records returned by one notification request.
pub const MAX_NOTIFICATION_LIMIT: u16 = 64;
/// Maximum notification policy rules retained by one host.
pub const MAX_NOTIFICATION_POLICIES: usize = 64;
/// Maximum subscription wait; callers may cancel earlier.
pub const MAX_NOTIFICATION_WAIT_MS: u32 = 5_000;

/// Semantic transition eligible for notification policy; never arbitrary status text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    /// The harness explicitly needs user action, or a channel message requests attention.
    Attention,
    /// The harness explicitly reported failure.
    Error,
    /// Validated working-to-idle transition for one agent pane.
    Idle,
    /// Explicit completion reported by the harness.
    Done,
    /// Aggregate session-wide notification when every observed live agent is idle.
    AllIdle,
}
impl NotificationKind {
    /// Every notification kind in appended wire order.
    pub const ALL: [Self; 5] = [
        Self::Attention,
        Self::Error,
        Self::Idle,
        Self::Done,
        Self::AllIdle,
    ];
}

/// User-attention intent carried by a committed channel message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelAttentionKind {
    /// An ordinary message that notifies the user by channel policy or direct address.
    Note,
    /// A question for the user.
    Question,
    /// A result or finding for the user.
    Report,
}

/// Authenticated source retained without credentials, conversation or terminal contents.
///
/// The wire forms are disjoint: pane sources require pane authority fields and
/// channel sources require message identity and intent. Neither accepts extra fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum NotificationSource {
    /// A transition reported by an authenticated pane integration.
    Pane(PaneNotificationSource),
    /// Attention intent from a committed channel message.
    Channel(ChannelNotificationSource),
    /// A session-wide aggregate derived from authenticated pane observations.
    Session(SessionNotificationSource),
}

impl NotificationSource {
    /// Session that owns the pane or channel.
    pub fn session(&self) -> &SessionInfo {
        match self {
            Self::Pane(source) => &source.session,
            Self::Channel(source) => &source.session,
            Self::Session(source) => &source.session,
        }
    }

    /// Workspace that owns the channel or contained the pane, when known.
    pub fn workspace_id(&self) -> Option<&str> {
        match self {
            Self::Pane(source) => source.workspace_id.as_deref(),
            Self::Channel(source) => Some(&source.workspace_id),
            Self::Session(_) => None,
        }
    }

    /// Pane identity for pane notifications only.
    pub fn pane_id(&self) -> Option<&str> {
        self.as_pane().map(|source| source.pane_id.as_str())
    }

    /// Pane-specific origin and process authority, when present.
    pub fn as_pane(&self) -> Option<&PaneNotificationSource> {
        match self {
            Self::Pane(source) => Some(source),
            Self::Channel(_) | Self::Session(_) => None,
        }
    }

    /// Validate the source's bounded identities and kind-specific authority.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Pane(source) => source.validate(),
            Self::Channel(source) => source.validate(),
            Self::Session(source) => source.validate(),
        }
    }
}

/// Authenticated origin of a pane observation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaneNotificationSource {
    /// Persistent session identity qualified by the observed runtime identities.
    pub session: SessionInfo,
    /// Workspace at observation time, qualified by the session.
    pub workspace_id: Option<String>,
    /// Window at observation time, qualified by the session.
    pub window_id: Option<String>,
    /// Pane at observation time, qualified by the session.
    pub pane_id: String,
    /// Authenticated harness integration.
    pub harness: HarnessKind,
    /// Foreground process identity qualified by its operating-system birth identity.
    pub process: ProcessIdentity,
    /// Managed launch identity when applicable; never a capture capability.
    pub launch_id: Option<String>,
    /// Exact managed native binding generation when applicable.
    pub binding_generation: Option<u64>,
}

impl PaneNotificationSource {
    /// Reject empty, control-containing or over-256-byte identities and invalid process IDs.
    /// Session names may contain up to 1024 UTF-8 bytes and must be valid session names.
    pub fn validate(&self) -> Result<()> {
        validate_source_session(&self.session)?;
        valid_id(&self.pane_id)?;
        valid_id(&self.process.birth)?;
        for value in [&self.workspace_id, &self.window_id, &self.launch_id]
            .into_iter()
            .flatten()
        {
            valid_id(value)?;
        }
        ensure!(
            self.process.pid != 0,
            "notification process ID must be nonzero"
        );
        Ok(())
    }
}

/// Session-wide aggregate origin without a pane, workspace, process or capability.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionNotificationSource {
    /// Persistent session identity qualified by the observed runtime identities.
    pub session: SessionInfo,
}
impl SessionNotificationSource {
    /// Validate bounded session identities and names.
    pub fn validate(&self) -> Result<()> {
        validate_source_session(&self.session)
    }
}

/// Body-free origin of attention from a committed channel message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelNotificationSource {
    /// Persistent session identity qualified by the observed runtime identities.
    pub session: SessionInfo,
    /// Owning workspace, qualified by the session.
    pub workspace_id: String,
    /// Stable channel identity in the owning session.
    pub channel_id: ChannelId,
    /// Immutable identity of the committed message.
    pub message_id: MessageId,
    /// Sequence of the committed message in its channel, not the host notification sequence.
    pub sequence: u64,
    /// User-attention intent of the message.
    pub intent: ChannelAttentionKind,
}

impl ChannelNotificationSource {
    /// Validate bounded session, workspace, channel and message identities and sequence.
    pub fn validate(&self) -> Result<()> {
        validate_source_session(&self.session)?;
        valid_id(&self.workspace_id)?;
        valid_id(self.channel_id.as_ref())?;
        valid_id(self.message_id.as_ref())?;
        ensure!(
            self.sequence > 0,
            "channel message sequence must be nonzero"
        );
        Ok(())
    }
}

fn validate_source_session(session: &SessionInfo) -> Result<()> {
    crate::valid_session_name(&session.name)?;
    ensure!(
        session.name.len() <= 1024,
        "notification session name exceeds limit"
    );
    for value in [
        &session.session_id,
        &session.daemon_id,
        &session.session_instance_id,
    ] {
        valid_id(value)?;
    }
    Ok(())
}

/// One durable semantic record; its presence does not imply provider delivery or display.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Notification {
    /// Durable, host-store-wide monotonically increasing sequence.
    pub sequence: u64,
    /// Stable record identity, bounded to 256 UTF-8 bytes.
    pub id: String,
    /// Authenticated origin at observation time.
    pub source: NotificationSource,
    /// Allowlisted semantic transition.
    pub kind: NotificationKind,
    /// Optional pane attention category: permission, question or auth; never arbitrary text.
    pub attention_kind: Option<String>,
    /// Observation time in Unix milliseconds, not a storage-commit receipt.
    pub observed_at_ms: u64,
    /// Retention expiry in Unix milliseconds.
    /// Channel retention uses the host acceptance clock, which can precede the
    /// original post time after a clock rollback.
    pub expires_at_ms: u64,
}
impl Notification {
    /// Validate bounded source identities, nonzero sequence, attention category and pane expiry.
    pub fn validate(&self) -> Result<()> {
        self.source.validate()?;
        valid_id(&self.id)?;
        ensure!(self.sequence > 0, "notification sequence must be nonzero");
        match &self.source {
            NotificationSource::Channel(_) => ensure!(
                self.kind == NotificationKind::Attention && self.attention_kind.is_none(),
                "channel notifications require attention kind without a pane attention category"
            ),
            NotificationSource::Session(_) => ensure!(
                self.kind == NotificationKind::AllIdle && self.attention_kind.is_none(),
                "session notifications require aggregate all-idle kind without an attention category"
            ),
            NotificationSource::Pane(_) => ensure!(
                self.kind != NotificationKind::AllIdle,
                "aggregate all-idle notification requires session source"
            ),
        }
        if !matches!(&self.source, NotificationSource::Channel(_)) {
            ensure!(
                self.expires_at_ms >= self.observed_at_ms,
                "notification expiry precedes observation"
            );
        }
        if let Some(kind) = &self.attention_kind {
            ensure!(
                self.kind == NotificationKind::Attention,
                "attention category requires attention notification"
            );
            ensure!(
                matches!(kind.as_str(), "permission" | "question" | "auth"),
                "unknown notification attention category"
            );
        }
        Ok(())
    }
}

/// Position in one durable host store, independent of daemon incarnation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NotificationCursor {
    /// Stable store identity, bounded to 256 UTF-8 bytes.
    pub store_id: String,
    /// Last examined sequence, including filtered-out records; zero is a valid baseline.
    pub sequence: u64,
    /// Persisted cumulative dropped-observation count acknowledged by this cursor.
    /// An older value reports a continuity gap once; the store rejects future values.
    pub loss_generation: u64,
}
impl NotificationCursor {
    /// Validate the bounded store identity; the store checks sequence and loss-generation ranges.
    pub fn validate(&self) -> Result<()> {
        valid_id(&self.store_id)
    }
}

/// AND-combined selectors; omitted selectors match every retained source.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NotificationScope {
    /// Persistent session identity, not its name or current daemon incarnation.
    pub session_id: Option<String>,
    /// Workspace selector within the selected sessions.
    pub workspace_id: Option<String>,
    /// Pane selector within the selected sessions.
    pub pane_id: Option<String>,
}
impl NotificationScope {
    /// Reject empty, control-containing or over-256-byte selectors.
    /// Session endpoints must additionally clamp to their own persistent session identity.
    pub fn validate(&self) -> Result<()> {
        for value in [&self.session_id, &self.workspace_id, &self.pane_id]
            .into_iter()
            .flatten()
        {
            valid_id(value)?;
        }
        Ok(())
    }
}

/// Bounded notification filtering shared by inspection and subscriptions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NotificationQuery {
    /// AND-combined source selectors.
    pub scope: NotificationScope,
    /// Allowed kinds; empty means all, with duplicates rejected.
    pub kinds: Vec<NotificationKind>,
    /// Maximum returned records, from 1 through 64 inclusive.
    pub limit: u16,
    /// Include channel attention alongside pane notifications, subject to the same filters.
    /// Defaults to false to preserve the pane-only response expected by older readers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_channel_attention: bool,
    /// Include session-wide aggregate alerts alongside pane notifications, subject to the same filters.
    /// Defaults to false to preserve the pane-only response expected by older readers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_session_aggregates: bool,
    /// Return channel notes as [`ChannelAttentionKind::Note`].
    /// Defaults to false, which returns them as [`ChannelAttentionKind::Report`] for older readers.
    /// It never selects records by itself; `include_channel_attention` does.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_channel_notes: bool,
}
impl Default for NotificationQuery {
    fn default() -> Self {
        Self {
            scope: NotificationScope::default(),
            kinds: Vec::new(),
            limit: MAX_NOTIFICATION_LIMIT,
            include_channel_attention: false,
            include_session_aggregates: false,
            supports_channel_notes: false,
        }
    }
}
impl NotificationQuery {
    /// Validate bounded selectors, unique kinds and the inclusive 1..64 record limit.
    pub fn validate(&self) -> Result<()> {
        self.scope.validate()?;
        valid_kinds(&self.kinds)?;
        ensure!(
            (1..=MAX_NOTIFICATION_LIMIT).contains(&self.limit),
            "notification limit must be 1..64"
        );
        Ok(())
    }
}

/// One scoped enabled-kind override; the most-specific matching rule wins.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NotificationPolicy {
    /// Host-wide when empty; workspace/pane rules require an explicit session identity.
    pub scope: NotificationScope,
    /// Enabled kinds; empty disables every kind in this scope.
    pub kinds: Vec<NotificationKind>,
}
impl Default for NotificationPolicy {
    fn default() -> Self {
        Self {
            scope: NotificationScope::default(),
            kinds: vec![
                NotificationKind::Attention,
                NotificationKind::Error,
                NotificationKind::AllIdle,
            ],
        }
    }
}
impl NotificationPolicy {
    /// Validate unique kinds and bounded, unambiguous session-qualified policy selectors.
    /// The host enforces the aggregate 64-rule limit and resolves matching specificity.
    pub fn validate(&self) -> Result<()> {
        self.scope.validate()?;
        valid_kinds(&self.kinds)?;
        ensure!(
            self.scope.session_id.is_some()
                || (self.scope.workspace_id.is_none() && self.scope.pane_id.is_none()),
            "notification workspace/pane policy requires a session identity"
        );
        Ok(())
    }
}

/// Explicit storage/observation health, not provider delivery status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationHealth {
    /// Whether observations and durable storage are currently healthy.
    pub healthy: bool,
    /// Bounded storage or observation diagnostic when unhealthy.
    pub error: Option<String>,
    /// Number of observations rejected or lost before durable commit.
    pub dropped_observations: u64,
    /// Number of currently retained records.
    pub retained: u64,
}

/// Bounded retained records and resumable progress; no read or delivery acknowledgement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationPage {
    /// Matching records in ascending sequence order, at most the requested limit.
    pub notifications: Vec<Notification>,
    /// Last examined store position, including nonmatching entries.
    pub cursor: NotificationCursor,
    /// Retention or overflow prevents claiming uninterrupted continuity.
    pub gap: bool,
    /// Another retained page is available after the cursor.
    pub has_more: bool,
    /// Storage and observation loss status.
    pub health: NotificationHealth,
}

/// Host-owned records and policy requests; validated before dispatch or queue admission.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub enum NotificationRequest {
    /// Inspect retained history; no cursor selects the newest retained page.
    Inspect {
        /// Bounded source, kind and page selectors.
        query: NotificationQuery,
        /// Resume after this cursor; foreign and future cursors are rejected by the store.
        after: Option<NotificationCursor>,
    },
    /// Wait for new records; no cursor establishes a baseline without replaying old alerts.
    Subscribe {
        /// Bounded source, kind and page selectors.
        query: NotificationQuery,
        /// Resume cursor, or absence to start at the current store head.
        after: Option<NotificationCursor>,
        /// Maximum cancellable wait in milliseconds, at most 5000.
        wait_ms: u32,
    },
    /// Read all retained scoped policy rules.
    PolicyGet {},
    /// Replace the rule for one exact scope; accepted only on the host endpoint.
    PolicySet {
        /// Enabled-kind override; at most 64 total rules may be retained.
        policy: NotificationPolicy,
    },
    /// Read observation/storage health even when the retained store cannot be opened.
    /// Does not fabricate a store identity or imply successful durable acceptance.
    Health {},
    /// Manage host-owned encrypted push destinations; never available through session control.
    Push {
        /// Authenticated host management operation.
        request: Box<PushRequest>,
    },
}
impl NotificationRequest {
    /// Reject invalid selectors, cursors, kinds, limits, policy or subscription wait.
    /// Receiving endpoints separately enforce session clamping and host-only writes.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Inspect { query, after } | Self::Subscribe { query, after, .. } => {
                query.validate()?;
                if let Some(after) = after {
                    after.validate()?;
                }
            }
            Self::PolicyGet {} | Self::Health {} => {}
            Self::PolicySet { policy } => policy.validate()?,
            Self::Push { request } => request.validate()?,
        }
        if let Self::Subscribe { wait_ms, .. } = self {
            ensure!(
                *wait_ms <= MAX_NOTIFICATION_WAIT_MS,
                "notification subscription wait exceeds 5000ms"
            );
        }
        Ok(())
    }
    /// Whether this operation requires the explicit authenticated host endpoint.
    pub fn host_only(&self) -> bool {
        matches!(self, Self::PolicySet { .. } | Self::Push { .. })
    }
}

/// Browser-compatible Web Push subscription; every field is confidential.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PushSubscription {
    /// HTTPS push-service capability URL.
    pub endpoint: String,
    /// Base64url uncompressed P-256 recipient public key.
    pub p256dh: String,
    /// Base64url recipient authentication secret.
    pub auth: String,
}
impl std::fmt::Debug for PushSubscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PushSubscription([REDACTED])")
    }
}
/// Explicit host-authorized private-provider network exceptions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PushEndpointPolicy {
    /// At most eight private-network CIDRs; public HTTPS remains the default.
    pub allow_private_cidrs: Vec<String>,
}
/// Exact destination revision used to fence replacement and revocation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PushRevision {
    /// Opaque destination identity.
    pub destination_id: String,
    /// Exact destination generation.
    pub generation: u64,
}
/// Public application-server identity; no private signing material.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushPublicKey {
    /// Base64url uncompressed SEC1 public key used when creating a subscription.
    pub public_key: String,
}
/// Secret-free projection of one retained destination generation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushDestinationInfo {
    /// Stable logical destination identity.
    pub destination_id: String,
    /// Monotonic administrative generation for mutation fencing.
    pub generation: u64,
    /// Generation of the subscription's encrypted challenge, omitted when equal to `generation`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_generation: Option<u64>,
    /// Pending, active, revoked or expired; never a device delivery status.
    pub state: String,
    /// Pending proof expiry, or the original deadline for a confirmed generation.
    pub challenge_expires_at_ms: u64,
    /// Jobs rejected by bounded admission for this generation.
    pub dropped_jobs: u64,
    /// Human-readable label, retained independently of retired subscription secrets.
    pub device_label: Option<String>,
    /// Source selectors, retained independently of retired subscription secrets.
    pub scope: Option<NotificationScope>,
    /// Selected semantic kinds; an empty list mutes automatic delivery.
    /// Legacy list projections may omit aggregate kinds while `enabled` still reflects the complete filter.
    pub kinds: Option<Vec<NotificationKind>>,
    /// Whether automatic event delivery is configured; independent of endpoint expiry.
    #[serde(default)]
    pub enabled: Option<bool>,
}
/// Bounded destination list, prioritizing every active and pending generation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushDestinationPage {
    /// At most 128 secret-free generations; older retired generations may be omitted.
    pub destinations: Vec<PushDestinationInfo>,
    /// Maximum retained projections returned by this request.
    pub retained_limit: u16,
    /// Whether the host understood the aggregate-aware list request; omitted for legacy readers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_all_idle: bool,
}
/// A durable encrypted-challenge admission receipt, not proof of receipt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushEnrollmentReceipt {
    /// Stable logical destination identity.
    pub destination_id: String,
    /// Exact pending generation required by confirmation.
    pub generation: u64,
    /// Pending proof state at acceptance.
    pub state: String,
    /// Deadline for authenticated confirmation of the encrypted nonce.
    pub challenge_expires_at_ms: u64,
    /// Durable challenge job identity for diagnostic inspection.
    pub job_id: String,
    /// End of the seven-day exact-request deduplication guarantee.
    pub idempotency_expires_at_ms: u64,
}
/// Exact committed destination generation after proof, update or revocation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushMutationReceipt {
    /// Stable logical destination identity.
    pub destination_id: String,
    /// Exact committed generation.
    pub generation: u64,
    /// Active or revoked; never a device delivery status.
    pub state: String,
    /// Revocation cannot retract network dispatch already admitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_flight_outcome: Option<String>,
    /// Filter-update deduplication deadline; proof and revocation are revision-idempotent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotency_expires_at_ms: Option<u64>,
}
/// Durable test receipt; identical request IDs deduplicate within its explicit horizon.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushTestReceipt {
    /// Stable durable job identity.
    pub job_id: String,
    /// Queued at admission; inspect diagnostics for subsequent provider outcomes.
    pub state: String,
    /// End of the seven-day exact-request deduplication guarantee.
    pub idempotency_expires_at_ms: u64,
}
/// Secret-free outcome of one bounded retained push job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushJobDiagnostic {
    /// Durable job identity.
    pub job_id: String,
    /// Stable logical destination identity.
    pub destination_id: String,
    /// Exact subscription generation used by this job.
    pub generation: u64,
    /// Challenge, notification or test.
    pub kind: String,
    /// Durable scheduling/provider outcome, never device delivery.
    pub state: String,
    /// Number of durably admitted network attempts.
    pub attempts: u32,
    /// Stable redacted outcome or absence before the first attempt.
    pub result: Option<String>,
}
/// Bounded push admission and attempt diagnostics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushDiagnostics {
    /// At most 128 most-recent job projections.
    pub jobs: Vec<PushJobDiagnostic>,
    /// Cumulative durable job admission losses, independent of diagnostic pruning.
    pub dropped_jobs: u64,
    /// Maximum retained job projections returned by this request.
    pub retained_limit: u16,
    /// Always false: HTTP acceptance never proves device delivery or display.
    pub acceptance_is_delivery: bool,
}

/// Authenticated, host-only push enrollment and diagnostics.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub enum PushRequest {
    /// Read the persistent host's public VAPID application-server key.
    PublicKey {},
    /// List secret-free pending and active destinations.
    List {
        /// Request complete semantic kinds; false preserves the legacy four-kind projection.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supports_all_idle: bool,
    },
    /// Enroll a pending subscription and queue one encrypted nonce challenge.
    Enroll {
        /// Seven-day idempotency key; retries within the receipt horizon require identical arguments.
        request_id: String,
        /// Recipient subscription; never returned by management reads.
        subscription: PushSubscription,
        /// Explicit endpoint network policy.
        policy: PushEndpointPolicy,
        /// Source selectors; no historical events are replayed.
        scope: NotificationScope,
        /// Semantic kinds to deliver.
        kinds: Vec<NotificationKind>,
        /// Active or expired current destination to replace only after successful proof.
        replaces: Option<PushRevision>,
        /// Optional human-readable device label, at most 160 UTF-8 bytes without controls.
        #[serde(default)]
        device_label: Option<String>,
    },
    /// Prove receipt of an encrypted challenge using its private nonce.
    Confirm {
        /// Pending destination identity.
        destination_id: String,
        /// Exact pending generation.
        generation: u64,
        /// Nonce received through the encrypted push channel.
        nonce: String,
    },
    /// Revoke a destination and cancel undispatched work.
    Revoke {
        /// Destination identity.
        destination_id: String,
        /// Exact destination generation.
        generation: u64,
    },
    /// Queue one idempotent encrypted test for an active destination.
    Test {
        /// Seven-day idempotency key; identical retries within the receipt horizon never duplicate sends.
        request_id: String,
        /// Active destination identity.
        destination_id: String,
        /// Exact active generation.
        generation: u64,
    },
    /// Read bounded secret-free provider attempt diagnostics.
    Diagnostics {},
    /// Replace future-event filters without changing the proven subscription.
    Update {
        /// Seven-day idempotency key for this exact filter replacement.
        request_id: String,
        /// Stable logical destination identity.
        destination_id: String,
        /// Exact active subscription generation to replace.
        generation: u64,
        /// Source selectors applied only to newly accepted events.
        scope: NotificationScope,
        /// Semantic kinds to deliver; an empty list disables automatic sends but permits explicit tests.
        kinds: Vec<NotificationKind>,
    },
}
impl std::fmt::Debug for PushRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PushRequest([REDACTED])")
    }
}
impl PushRequest {
    /// Reject unbounded secrets, malformed revisions and ambiguous semantic selectors.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::PublicKey {} | Self::List { .. } | Self::Diagnostics {} => {}
            Self::Enroll {
                request_id,
                subscription,
                policy,
                scope,
                kinds,
                replaces,
                device_label,
            } => {
                valid_id(request_id)?;
                ensure!(
                    !subscription.endpoint.is_empty() && subscription.endpoint.len() <= 4096,
                    "push endpoint exceeds bound"
                );
                ensure!(
                    !subscription.p256dh.is_empty() && subscription.p256dh.len() <= 128,
                    "invalid push recipient key bound"
                );
                ensure!(
                    !subscription.auth.is_empty() && subscription.auth.len() <= 128,
                    "invalid push authentication bound"
                );
                ensure!(
                    policy.allow_private_cidrs.len() <= 8
                        && policy
                            .allow_private_cidrs
                            .iter()
                            .all(|cidr| !cidr.is_empty() && cidr.len() <= 64),
                    "push endpoint policy exceeds bound"
                );
                scope.validate()?;
                valid_kinds(kinds)?;
                ensure!(
                    device_label.as_ref().is_none_or(
                        |label| label.len() <= 160 && !label.chars().any(char::is_control)
                    ),
                    "push device label exceeds bound or contains controls"
                );
                if let Some(revision) = replaces {
                    valid_id(&revision.destination_id)?;
                    ensure!(
                        revision.generation > 0 && revision.generation <= i64::MAX as u64,
                        "invalid push generation"
                    );
                }
            }
            Self::Confirm {
                destination_id,
                generation,
                nonce,
            } => {
                valid_id(destination_id)?;
                ensure!(
                    *generation > 0 && *generation <= i64::MAX as u64,
                    "invalid push generation"
                );
                ensure!(
                    !nonce.is_empty() && nonce.len() <= 128,
                    "invalid push challenge bound"
                );
            }
            Self::Update {
                request_id,
                destination_id,
                generation,
                scope,
                kinds,
            } => {
                valid_id(request_id)?;
                valid_id(destination_id)?;
                ensure!(
                    *generation > 0 && *generation < i64::MAX as u64,
                    "invalid push generation"
                );
                scope.validate()?;
                valid_kinds(kinds)?;
            }
            Self::Revoke {
                destination_id,
                generation,
            }
            | Self::Test {
                destination_id,
                generation,
                ..
            } => {
                valid_id(destination_id)?;
                ensure!(
                    *generation > 0 && *generation <= i64::MAX as u64,
                    "invalid push generation"
                );
                if let Self::Test { request_id, .. } = self {
                    valid_id(request_id)?;
                }
            }
        }
        Ok(())
    }
}

fn valid_id(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= MAX_NOTIFICATION_ID_BYTES
            && !value.chars().any(char::is_control),
        "notification identity must be nonempty, control-free and at most 256 UTF-8 bytes"
    );
    Ok(())
}

fn valid_kinds(kinds: &[NotificationKind]) -> Result<()> {
    ensure!(
        kinds.len() <= NotificationKind::ALL.len(),
        "too many notification kinds"
    );
    for (index, kind) in kinds.iter().enumerate() {
        ensure!(
            !kinds[..index].contains(kind),
            "duplicate notification kind"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_preserve_only_bounded_identity_and_allowlisted_attention_semantics() {
        let mut notification = Notification {
            sequence: 1,
            id: "notification".into(),
            source: NotificationSource::Pane(PaneNotificationSource {
                session: SessionInfo {
                    name: "session name".into(),
                    session_id: "session".into(),
                    daemon_id: "daemon".into(),
                    session_instance_id: "instance".into(),
                },
                workspace_id: Some("workspace".into()),
                window_id: Some("window".into()),
                pane_id: "pane".into(),
                harness: HarnessKind::Omp,
                process: ProcessIdentity {
                    pid: 1,
                    birth: "birth".into(),
                },
                launch_id: Some("launch".into()),
                binding_generation: Some(0),
            }),
            kind: NotificationKind::Attention,
            attention_kind: Some("permission".into()),
            observed_at_ms: 100,
            expires_at_ms: 200,
        };
        assert!(notification.validate().is_ok());
        notification.attention_kind = Some("arbitrary prompt text".into());
        assert!(notification.validate().is_err());
        for kind in ["permission", "question", "auth"] {
            notification.attention_kind = Some(kind.into());
            assert!(notification.validate().is_ok());
        }
        notification.kind = NotificationKind::Error;
        assert!(notification.validate().is_err());
        notification.attention_kind = None;
        assert!(notification.validate().is_ok());
        notification.kind = NotificationKind::AllIdle;
        assert!(notification.validate().is_err());
        notification.kind = NotificationKind::Error;
        assert!(notification.validate().is_ok());
        let mut source = notification.source.as_pane().unwrap().clone();
        source.process.pid = 0;
        assert!(source.validate().is_err());
        source.process.pid = 1;
        source.process.birth = "x".repeat(257);
        assert!(source.validate().is_err());
        notification.expires_at_ms = 99;
        assert!(notification.validate().is_err());
        notification.expires_at_ms = 200;
        notification.sequence = 0;
        assert!(notification.validate().is_err());
        let mut source = serde_json::to_value(&notification.source).unwrap();
        source["token"] = serde_json::json!("secret");
        assert!(serde_json::from_value::<NotificationSource>(source).is_err());
    }

    #[test]
    fn pane_source_keeps_legacy_json_shape() {
        let legacy = serde_json::json!({
            "session": {
                "name": "session name",
                "session_id": "session",
                "daemon_id": "daemon",
                "session_instance_id": "instance",
            },
            "workspace_id": null,
            "window_id": null,
            "pane_id": "pane",
            "harness": "omp",
            "process": { "pid": 1, "birth": "birth" },
            "launch_id": null,
            "binding_generation": null,
        });
        let source: NotificationSource = serde_json::from_value(legacy.clone()).unwrap();
        let pane = source.as_pane().unwrap();
        assert_eq!(source.session(), &pane.session);
        assert_eq!(source.pane_id(), Some("pane"));
        assert_eq!(source.workspace_id(), None);
        assert_eq!(serde_json::to_value(source).unwrap(), legacy);

        let mut mixed = legacy;
        mixed["channel_id"] = serde_json::json!("channel");
        assert!(serde_json::from_value::<NotificationSource>(mixed).is_err());
    }

    #[test]
    fn channel_sources_are_body_free_and_disjoint_from_pane_sources() {
        for (intent, json_intent) in [
            (ChannelAttentionKind::Note, "note"),
            (ChannelAttentionKind::Question, "question"),
            (ChannelAttentionKind::Report, "report"),
        ] {
            let value = serde_json::json!({
                "session": {
                    "name": "session name",
                    "session_id": "session",
                    "daemon_id": "daemon",
                    "session_instance_id": "instance",
                },
                "workspace_id": "workspace",
                "channel_id": "channel",
                "message_id": "message",
                "sequence": 42,
                "intent": json_intent,
            });
            let source: NotificationSource = serde_json::from_value(value.clone()).unwrap();
            let NotificationSource::Channel(channel) = &source else {
                panic!("expected channel source");
            };
            assert_eq!(channel.intent, intent);
            assert_eq!(source.session(), &channel.session);
            assert_eq!(source.workspace_id(), Some("workspace"));
            assert_eq!(source.pane_id(), None);
            assert!(source.as_pane().is_none());
            assert_eq!(serde_json::to_value(&source).unwrap(), value);

            for field in ["pane_id", "text"] {
                let mut mixed = value.clone();
                mixed[field] = serde_json::json!("unexpected");
                assert!(serde_json::from_value::<NotificationSource>(mixed).is_err());
            }
            let mut incomplete = value.clone();
            incomplete["workspace_id"] = serde_json::Value::Null;
            assert!(serde_json::from_value::<NotificationSource>(incomplete).is_err());

            let mut unknown = value;
            unknown["intent"] = serde_json::json!("progress");
            assert!(serde_json::from_value::<NotificationSource>(unknown).is_err());
        }
    }

    #[test]
    fn channel_attention_validates_metadata_without_a_pane_attention_category() {
        let mut source = ChannelNotificationSource {
            session: SessionInfo {
                name: "session name".into(),
                session_id: "session".into(),
                daemon_id: "daemon".into(),
                session_instance_id: "instance".into(),
            },
            workspace_id: "workspace".into(),
            channel_id: ChannelId("channel".into()),
            message_id: MessageId("message".into()),
            sequence: 42,
            intent: ChannelAttentionKind::Report,
        };
        source.sequence = 0;
        assert!(source.validate().is_err());
        source.sequence = 42;
        source.workspace_id.clear();
        assert!(source.validate().is_err());
        source.workspace_id = "workspace".into();
        source.channel_id = ChannelId("bad\nidentity".into());
        assert!(source.validate().is_err());
        source.channel_id = ChannelId("channel".into());
        source.message_id = MessageId("x".repeat(257));
        assert!(source.validate().is_err());
        source.message_id = MessageId("message".into());

        let mut notification = Notification {
            sequence: 1,
            id: "notification".into(),
            source: NotificationSource::Channel(source),
            kind: NotificationKind::Attention,
            attention_kind: None,
            observed_at_ms: 100,
            expires_at_ms: 200,
        };
        assert!(notification.validate().is_ok());
        notification.expires_at_ms = 99;
        assert!(notification.validate().is_ok());
        notification.attention_kind = Some("question".into());
        assert!(notification.validate().is_err());
        notification.attention_kind = None;
        notification.kind = NotificationKind::Done;
        assert!(notification.validate().is_err());
    }

    #[test]
    fn session_aggregate_source_is_disjoint_and_requires_all_idle() {
        let session = SessionInfo {
            name: "session name".into(),
            session_id: "session".into(),
            daemon_id: "daemon".into(),
            session_instance_id: "instance".into(),
        };
        let value = serde_json::json!({"session": session});
        let source: NotificationSource = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(
            source,
            NotificationSource::Session(SessionNotificationSource {
                session: session.clone()
            })
        );
        assert_eq!(source.session(), &session);
        assert_eq!(source.workspace_id(), None);
        assert_eq!(source.pane_id(), None);
        assert!(source.as_pane().is_none());
        assert_eq!(serde_json::to_value(&source).unwrap(), value);
        for field in ["pane_id", "workspace_id", "channel_id", "process"] {
            let mut mixed = value.clone();
            mixed[field] = serde_json::json!("unexpected");
            assert!(serde_json::from_value::<NotificationSource>(mixed).is_err());
        }
        let mut notification = Notification {
            sequence: 1,
            id: "notification".into(),
            source,
            kind: NotificationKind::AllIdle,
            attention_kind: None,
            observed_at_ms: 100,
            expires_at_ms: 200,
        };
        assert!(notification.validate().is_ok());
        notification.kind = NotificationKind::Idle;
        assert!(notification.validate().is_err());
        notification.kind = NotificationKind::AllIdle;
        notification.attention_kind = Some("question".into());
        assert!(notification.validate().is_err());
        notification.attention_kind = None;
        notification.expires_at_ms = 99;
        assert!(notification.validate().is_err());
    }

    #[test]
    fn default_policy_enables_attention_error_and_aggregate_idle_only() {
        let policy = NotificationPolicy::default();
        assert_eq!(policy.scope, NotificationScope::default());
        assert_eq!(
            policy.kinds,
            vec![
                NotificationKind::Attention,
                NotificationKind::Error,
                NotificationKind::AllIdle,
            ]
        );
        assert!(!policy.kinds.contains(&NotificationKind::Idle));
        assert!(!policy.kinds.contains(&NotificationKind::Done));
        assert_eq!(NotificationKind::ALL.len(), 5);
        assert_eq!(NotificationKind::ALL[4], NotificationKind::AllIdle);
    }

    #[test]
    fn selectors_and_policy_enforce_byte_bounds_and_qualification() {
        let mut scope = NotificationScope {
            session_id: Some("é".repeat(128)),
            ..Default::default()
        };
        assert!(scope.validate().is_ok());
        scope.session_id.as_mut().unwrap().push('é');
        assert!(scope.validate().is_err());
        for invalid in ["", "bad\nidentity", "bad\0identity"] {
            scope.session_id = Some(invalid.into());
            assert!(scope.validate().is_err());
        }
        let mut policy = NotificationPolicy {
            scope: NotificationScope {
                pane_id: Some("pane".into()),
                ..Default::default()
            },
            kinds: Vec::new(),
        };
        assert!(policy.validate().is_err());
        policy.scope.session_id = Some("session".into());
        assert!(policy.validate().is_ok());
        policy.kinds = vec![NotificationKind::Attention; 2];
        assert!(policy.validate().is_err());
        policy.kinds = NotificationKind::ALL.to_vec();
        assert!(policy.validate().is_ok());
        policy.kinds.push(NotificationKind::Attention);
        assert!(policy.validate().is_err());
    }

    #[test]
    fn legacy_notification_query_json_stays_pane_only() {
        let mut json = serde_json::json!({
            "scope": {"session_id": null, "workspace_id": null, "pane_id": null},
            "kinds": [],
            "limit": 64,
        });
        let query = serde_json::from_value::<NotificationQuery>(json.clone()).unwrap();
        assert_eq!(query, NotificationQuery::default());
        assert!(!query.include_channel_attention);
        assert_eq!(serde_json::to_value(query).unwrap(), json);

        json["include_channel_attention"] = serde_json::json!(true);
        let query = serde_json::from_value::<NotificationQuery>(json.clone()).unwrap();
        assert!(query.include_channel_attention);
        assert!(!query.include_session_aggregates);
        assert_eq!(serde_json::to_value(query).unwrap(), json);

        json["include_session_aggregates"] = serde_json::json!(true);
        let query = serde_json::from_value::<NotificationQuery>(json.clone()).unwrap();
        assert!(query.include_channel_attention);
        assert!(query.include_session_aggregates);
        assert!(!query.supports_channel_notes);
        assert_eq!(serde_json::to_value(query).unwrap(), json);

        json["supports_channel_notes"] = serde_json::json!(true);
        let query = serde_json::from_value::<NotificationQuery>(json.clone()).unwrap();
        assert!(query.supports_channel_notes);
        assert_eq!(serde_json::to_value(query).unwrap(), json);
    }

    #[test]
    fn request_validation_rejects_limits_waits_and_bad_cursors() {
        for limit in [0, 65, u16::MAX] {
            let query = NotificationQuery {
                limit,
                ..Default::default()
            };
            assert!(
                NotificationRequest::Inspect { query, after: None }
                    .validate()
                    .is_err()
            );
        }
        let subscribe = |wait_ms| NotificationRequest::Subscribe {
            query: NotificationQuery::default(),
            after: None,
            wait_ms,
        };
        assert!(subscribe(0).validate().is_ok());
        assert!(subscribe(5000).validate().is_ok());
        assert!(subscribe(5001).validate().is_err());
        let after = Some(NotificationCursor {
            store_id: String::new(),
            sequence: 0,
            loss_generation: 0,
        });
        assert!(
            NotificationRequest::Inspect {
                query: NotificationQuery::default(),
                after
            }
            .validate()
            .is_err()
        );
        assert!(
            NotificationCursor {
                store_id: "store".into(),
                sequence: 0,
                loss_generation: 0
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn push_list_keeps_legacy_request_shape_and_opt_in_field() {
        let legacy: PushRequest = serde_json::from_str(r#"{"method":"list"}"#).unwrap();
        assert_eq!(
            legacy,
            PushRequest::List {
                supports_all_idle: false
            }
        );
        assert_eq!(
            serde_json::to_value(&legacy).unwrap(),
            serde_json::json!({"method": "list"})
        );
        let complete = PushRequest::List {
            supports_all_idle: true,
        };
        let value = serde_json::to_value(&complete).unwrap();
        assert_eq!(value["supports_all_idle"], true);
        assert_eq!(
            serde_json::from_value::<PushRequest>(value).unwrap(),
            complete
        );
    }

    #[test]
    fn empty_requests_preserve_json_shape_and_reject_unrecognized_fields() {
        for (method, request) in [
            ("policy_get", NotificationRequest::PolicyGet {}),
            ("health", NotificationRequest::Health {}),
        ] {
            let value = serde_json::json!({"method":method});
            assert_eq!(serde_json::to_value(&request).unwrap(), value);
            assert_eq!(
                serde_json::from_value::<NotificationRequest>(value).unwrap(),
                request
            );
            for field in ["prompt", "token", "query"] {
                let mut value = serde_json::json!({"method":method});
                value[field] = serde_json::json!("must not be accepted");
                assert!(serde_json::from_value::<NotificationRequest>(value).is_err());
            }
        }
    }

    #[test]
    fn serde_rejects_arbitrary_semantics_and_unknown_fields() {
        assert!(serde_json::from_str::<NotificationKind>("\"prompt\"").is_err());
        assert!(
            serde_json::from_value::<NotificationRequest>(
                serde_json::json!({"method":"policy_get","prompt":"secret"})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<NotificationScope>(serde_json::json!({"token":"secret"}))
                .is_err()
        );
        assert_eq!(
            serde_json::to_value(NotificationKind::Attention).unwrap(),
            "attention"
        );
        assert_eq!(
            serde_json::to_value(NotificationKind::AllIdle).unwrap(),
            "all_idle"
        );
        assert!(
            serde_json::from_value::<NotificationCursor>(
                serde_json::json!({"store_id":"store","sequence":0})
            )
            .is_err()
        );
        let cursor = NotificationCursor {
            store_id: "store".into(),
            sequence: 7,
            loss_generation: 3,
        };
        let value = serde_json::to_value(&cursor).unwrap();
        assert_eq!(value["loss_generation"], 3);
        assert_eq!(
            serde_json::from_value::<NotificationCursor>(value).unwrap(),
            cursor
        );
    }
}
