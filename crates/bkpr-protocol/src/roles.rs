//! Session-local workspace role identity, user decisions and live projections.

use crate::channels::{ChannelId, ChannelMentionBinding, Participant, valid_id};
use anyhow::Result;
use serde::{Deserialize, Serialize};

/// Maximum lifetime of an undecided request, measured by the backend's monotonic clock.
pub const APPROVAL_TIMEOUT_MS: u64 = 120_000;

/// Maximum characters in the reason shown beside a join request.
pub const MAX_JOIN_REASON_CHARS: usize = 200;

/// Check the one-line reason an agent attaches to a join request.
pub(crate) fn valid_join_reason(value: &str) -> Result<()> {
    anyhow::ensure!(
        !value.trim().is_empty()
            && value.chars().count() <= MAX_JOIN_REASON_CHARS
            && !value
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')),
        "join reason must be one line of 1 to 200 characters"
    );
    Ok(())
}

/// A role the session user can grant to one live launch in a workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceRole {
    /// May relay the user's intent for work in this workspace, not act as the user.
    Coordinator,
}

/// Exact identity of one tenure, never reused or restored.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RoleGrantId(
    /// Opaque backend-assigned identity, not a credential.
    pub String,
);

/// Exact identity of one pending request, never reused.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RoleRequestId(
    /// Opaque backend-assigned identity, not a credential.
    pub String,
);

/// How the user authorized a grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleOrigin {
    /// The user approved a pending request.
    Approval,
    /// The user explicitly set the role with a command.
    Command,
}

/// Historical authorship when stored in a post, not evidence of current delegation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleAttribution {
    /// Server-observed role.
    pub role: WorkspaceRole,
    /// Exact tenure at the time of observation.
    pub grant_id: RoleGrantId,
}

/// Current role tenure in an owning workspace. No field grants access to another source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleGrant {
    /// Exact tenure.
    pub id: RoleGrantId,
    /// Owning workspace.
    pub workspace_id: String,
    /// Granted role.
    pub role: WorkspaceRole,
    /// Exact holder observed at grant time. Authority belongs to its launch, not its label.
    pub holder: ChannelMentionBinding,
    /// Holder label shown on the approved prompt, or observed at direct command admission.
    pub display_name: String,
    /// User authorization path.
    pub origin: RoleOrigin,
    /// Grant time in Unix milliseconds.
    pub granted_at_ms: u64,
    /// Private thread for this tenure.
    pub channel_id: ChannelId,
}

/// User-visible metadata for a managed private thread; archived threads are user-only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleThread {
    /// Role associated with this tenure.
    pub role: WorkspaceRole,
    /// No live grant owns this thread; the user can read but not post or manage it.
    pub archived: bool,
}

/// A prompt visible only to the eligible registered attachment selected by the backend.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleApproval {
    /// Exact pending request identity.
    pub id: RoleRequestId,
    /// Nonzero generation of this prompt. Holder or recipient changes invalidate older decisions.
    pub decision_generation: u64,
    /// Owning workspace.
    pub workspace_id: String,
    /// Requested role.
    pub role: WorkspaceRole,
    /// Exact requester selected for the decision fence.
    pub requester: ChannelMentionBinding,
    /// Display label for the requester; never an authorization selector.
    pub participant: Participant,
    /// Prior holder shown to the user, if any.
    pub prior_holder: Option<RoleGrant>,
    /// Owning workspace display name as observed when the prompt was issued.
    pub workspace_name: String,
    /// Display deadline in Unix milliseconds; only the backend decides expiry.
    pub expires_at_ms: u64,
}

/// A join prompt visible only to the attachment selected to answer it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JoinApproval {
    /// Exact pending request identity, unique across role and join requests.
    pub id: RoleRequestId,
    /// Nonzero generation of this prompt. Recipient changes invalidate older decisions.
    pub decision_generation: u64,
    /// Owning workspace.
    pub workspace_id: String,
    /// Owning workspace display name as observed when the prompt was issued.
    pub workspace_name: String,
    /// Channel the session asked to join.
    pub channel_id: ChannelId,
    /// Channel display name as observed when the prompt was issued.
    pub channel_name: String,
    /// Exact requester selected for the decision fence.
    pub requester: ChannelMentionBinding,
    /// Display label for the requester; never an authorization selector.
    pub participant: Participant,
    /// The session's own one-line reason. Untrusted display text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Display deadline in Unix milliseconds; only the backend decides expiry.
    pub expires_at_ms: u64,
}

/// One exact pending question assigned to a registered attachment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Approval {
    /// Grant or replace a workspace role.
    Role(RoleApproval),
    /// Add a session to a channel.
    Join(JoinApproval),
}

impl Approval {
    /// Unique request identity across both kinds of approval.
    pub fn id(&self) -> &RoleRequestId {
        match self {
            Self::Role(prompt) => &prompt.id,
            Self::Join(prompt) => &prompt.id,
        }
    }

    /// The exact launch and conversation binding displayed for this request.
    pub fn requester(&self) -> &ChannelMentionBinding {
        match self {
            Self::Role(prompt) => &prompt.requester,
            Self::Join(prompt) => &prompt.requester,
        }
    }

    /// Owning workspace of the request.
    pub fn workspace_id(&self) -> &str {
        match self {
            Self::Role(prompt) => &prompt.workspace_id,
            Self::Join(prompt) => &prompt.workspace_id,
        }
    }

    /// Display deadline in Unix milliseconds. The backend enforces expiry.
    pub fn expires_at_ms(&self) -> u64 {
        match self {
            Self::Role(prompt) => prompt.expires_at_ms,
            Self::Join(prompt) => prompt.expires_at_ms,
        }
    }

    /// Generation required for a decision on this displayed prompt.
    pub fn decision_generation(&self) -> u64 {
        match self {
            Self::Role(prompt) => prompt.decision_generation,
            Self::Join(prompt) => prompt.decision_generation,
        }
    }

    /// Combine the two snapshot lists in deadline order, breaking ties by request ID.
    pub fn from_snapshot(roles: Vec<RoleApproval>, joins: Vec<JoinApproval>) -> Vec<Self> {
        let mut prompts: Vec<_> = roles
            .into_iter()
            .map(Self::Role)
            .chain(joins.into_iter().map(Self::Join))
            .collect();
        prompts.sort_unstable_by(|a, b| {
            a.expires_at_ms()
                .cmp(&b.expires_at_ms())
                .then_with(|| a.id().0.cmp(&b.id().0))
        });
        prompts
    }

    /// Build a decision bound to the displayed requester, generation and prior holder or channel.
    pub fn decision(&self, approve: bool) -> RoleRequest {
        match self {
            Self::Role(approval) => RoleRequest::Decide {
                request_id: approval.id.clone(),
                decision_generation: approval.decision_generation,
                requester: approval.requester.clone(),
                expected_holder: approval
                    .prior_holder
                    .as_ref()
                    .map(|holder| holder.id.clone()),
                approve,
            },
            Self::Join(approval) => RoleRequest::DecideJoin {
                request_id: approval.id.clone(),
                decision_generation: approval.decision_generation,
                requester: approval.requester.clone(),
                channel_id: approval.channel_id.clone(),
                approve,
            },
        }
    }
}

/// Registered-session user operations. Agent tools cannot dispatch these operations.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub enum RoleRequest {
    /// Opt into role events and report local input eligibility. A true report records activity.
    Activity {
        /// False for a read-only or locally ineligible attachment.
        eligible: bool,
    },
    /// Current grants and prompts assigned to this exact attachment.
    Snapshot {},
    /// Decide the exact prompt shown to the user. A stale fence never grants or denies.
    Decide {
        /// Prompt being answered.
        request_id: RoleRequestId,
        /// Exact nonzero generation from the displayed prompt.
        decision_generation: u64,
        /// Exact requester shown in the prompt.
        requester: ChannelMentionBinding,
        /// Prior tenure shown in the prompt, or absent if it was vacant.
        expected_holder: Option<RoleGrantId>,
        /// True approves; false permanently denies this request.
        approve: bool,
    },
    /// Direct user command; does not request consent and never uses a display name as identity.
    Set {
        /// Owning workspace, from the selected workspace view.
        workspace_id: String,
        /// Role to set.
        role: WorkspaceRole,
        /// Exact selected launcher and binding; absent explicitly revokes.
        target: Option<ChannelMentionBinding>,
    },
    /// Decide the exact join prompt shown to the user. A stale fence never adds or refuses.
    DecideJoin {
        /// Prompt being answered.
        request_id: RoleRequestId,
        /// Exact nonzero generation from the displayed prompt.
        decision_generation: u64,
        /// Exact requester shown in the prompt.
        requester: ChannelMentionBinding,
        /// Channel shown in the prompt.
        channel_id: ChannelId,
        /// True adds the requester; false refuses it for the rest of its session.
        approve: bool,
    },
}

impl RoleRequest {
    /// Check bounded structural selectors. Does not authorize or resolve them.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Activity { .. } | Self::Snapshot {} => Ok(()),
            Self::Decide {
                request_id,
                decision_generation,
                requester,
                expected_holder,
                ..
            } => {
                valid_id(&request_id.0)?;
                anyhow::ensure!(
                    *decision_generation != 0,
                    "missing role decision generation"
                );
                requester.validate()?;
                if let Some(id) = expected_holder {
                    valid_id(&id.0)?;
                }
                Ok(())
            }
            Self::Set {
                workspace_id,
                target,
                ..
            } => {
                valid_id(workspace_id)?;
                if let Some(target) = target {
                    target.validate()?;
                }
                Ok(())
            }
            Self::DecideJoin {
                request_id,
                decision_generation,
                requester,
                channel_id,
                ..
            } => {
                valid_id(&request_id.0)?;
                anyhow::ensure!(
                    *decision_generation != 0,
                    "missing role decision generation"
                );
                requester.validate()?;
                valid_id(channel_id.as_ref())
            }
        }
    }
}

/// Typed outcome of a registered user's role operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RoleResponse {
    /// Role-event support is active for this attachment.
    Activity {},
    /// Replace the current session role projection and this attachment's prompt list.
    Snapshot {
        /// Latest session role-event revision represented by the snapshot.
        revision: u64,
        /// Current committed grants. Does not include historical tenures.
        grants: Vec<RoleGrant>,
        /// Only prompts currently assigned to the caller.
        approvals: Vec<RoleApproval>,
        /// Only join prompts currently assigned to the caller.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        join_approvals: Vec<JoinApproval>,
    },
    /// The command or decision was accepted, independently of native wake delivery.
    Updated {
        /// Resulting tenure, if a grant is current.
        grant: Option<RoleGrant>,
    },
}

/// Invalidate the live role/roster projection and this attachment's assigned prompts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleEvent {
    /// Session-local revision. Refresh the bounded role snapshot, not a stored prompt.
    pub revision: u64,
    /// Which attachment projection changed.
    pub kind: RoleEventKind,
}

/// Role projections that a registered client can refresh independently.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleEventKind {
    /// Session-wide role or current channel roster change.
    Roster,
    /// The receiving attachment's assigned approvals changed or were withdrawn.
    Approvals,
}

/// Whether a live launch gained or lost a tenure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleWakeChange {
    /// A user authorized this tenure for the recipient.
    Granted,
    /// This tenure no longer authorizes new work.
    Revoked,
}

/// Recipient-scoped native notification pointer, not proof of current delegation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleWake {
    /// Workspace owning the tenure.
    pub workspace_id: String,
    /// Role affected by this change.
    pub role: WorkspaceRole,
    /// Exact tenure that changed.
    pub grant_id: RoleGrantId,
    /// Change observed when the backend queued the pointer.
    pub change: RoleWakeChange,
}

impl RoleWake {
    /// Check bounded identifiers before displaying a managed native wake.
    pub fn validate(&self) -> Result<()> {
        valid_id(&self.workspace_id)?;
        valid_id(&self.grant_id.0)
    }
}

/// The user's answer to a join request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinWakeChange {
    /// The recipient is now a member.
    Joined,
    /// The user refused; asking again in this session returns the same refusal.
    Refused,
}

/// Recipient-scoped pointer to a settled join request, not proof of current access.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JoinWake {
    /// Workspace owning the channel.
    pub workspace_id: String,
    /// Channel the recipient asked to join.
    pub channel_id: ChannelId,
    /// Answer observed when the backend queued the pointer.
    pub change: JoinWakeChange,
}

impl JoinWake {
    /// Check bounded identifiers before displaying a managed native wake.
    pub fn validate(&self) -> Result<()> {
        valid_id(&self.workspace_id)?;
        valid_id(self.channel_id.as_ref())
    }
}
