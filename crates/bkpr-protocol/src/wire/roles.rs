use super::channels::{
    read_mention_binding, read_participant, write_mention_binding, write_participant,
};
use super::types::{read_optional_text, read_text, write_optional_text, write_text};
use super::{Budget, g};
use crate::channels::{
    ChannelId, ChannelMentionBinding, Participant, ParticipantKind, valid_id, valid_name,
};
use crate::roles::*;
use anyhow::{Result, ensure};
use planus::{Builder, Offset, UnionOffset};

pub(super) fn write_request(
    b: &mut Builder,
    request: &RoleRequest,
    budget: &mut Budget,
    depth: usize,
) -> Result<UnionOffset<g::RoleRequest>> {
    budget.node(depth)?;
    request.validate()?;
    Ok(match request {
        RoleRequest::Activity { eligible } => {
            let offset = g::RoleRequestActivity::create(b, *eligible);
            g::RoleRequest::create_role_request_activity(b, offset)
        }
        RoleRequest::Snapshot {} => {
            let offset = g::RoleRequestSnapshot::create(b);
            g::RoleRequest::create_role_request_snapshot(b, offset)
        }
        RoleRequest::Decide {
            request_id,
            decision_generation,
            requester,
            expected_holder,
            approve,
        } => {
            let id = write_text(b, &request_id.0, budget)?;
            let requester = write_mention_binding(b, requester, budget, depth + 1)?;
            let holder = expected_holder
                .as_ref()
                .map(|id| write_text(b, &id.0, budget))
                .transpose()?;
            let offset = g::RoleRequestDecide::create(
                b,
                id,
                requester,
                holder,
                *approve,
                *decision_generation,
            );
            g::RoleRequest::create_role_request_decide(b, offset)
        }
        RoleRequest::Set {
            workspace_id,
            role,
            target,
        } => {
            let workspace = write_text(b, workspace_id, budget)?;
            let target = target
                .as_ref()
                .map(|v| write_mention_binding(b, v, budget, depth + 1))
                .transpose()?;
            let offset = g::RoleRequestSet::create(b, workspace, write_role(*role), target);
            g::RoleRequest::create_role_request_set(b, offset)
        }
        RoleRequest::DecideJoin {
            request_id,
            decision_generation,
            requester,
            channel_id,
            approve,
        } => {
            let id = write_text(b, &request_id.0, budget)?;
            let requester = write_mention_binding(b, requester, budget, depth + 1)?;
            let channel = write_text(b, channel_id.as_ref(), budget)?;
            let offset = g::RoleRequestDecideJoin::create(
                b,
                id,
                requester,
                channel,
                *approve,
                *decision_generation,
            );
            g::RoleRequest::create_role_request_decide_join(b, offset)
        }
    })
}

pub(super) fn read_request(
    request: g::RoleRequestRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<RoleRequest> {
    budget.node(depth)?;
    let request = match request {
        g::RoleRequestRef::RoleRequestActivity(v) => RoleRequest::Activity {
            eligible: v.eligible()?,
        },
        g::RoleRequestRef::RoleRequestSnapshot(_) => RoleRequest::Snapshot {},
        g::RoleRequestRef::RoleRequestDecide(v) => RoleRequest::Decide {
            request_id: RoleRequestId(read_id(v.request_id()?, budget)?),
            decision_generation: v.decision_generation()?,
            requester: read_mention_binding(v.requester()?, budget, depth + 1)?,
            expected_holder: v
                .expected_holder()?
                .map(|id| read_id(id, budget).map(RoleGrantId))
                .transpose()?,
            approve: v.approve()?,
        },
        g::RoleRequestRef::RoleRequestSet(v) => RoleRequest::Set {
            workspace_id: read_id(v.workspace_id()?, budget)?,
            role: read_role(v.role()?),
            target: v
                .target()?
                .map(|v| read_mention_binding(v, budget, depth + 1))
                .transpose()?,
        },
        g::RoleRequestRef::RoleRequestDecideJoin(v) => RoleRequest::DecideJoin {
            request_id: RoleRequestId(read_id(v.request_id()?, budget)?),
            decision_generation: v.decision_generation()?,
            requester: read_mention_binding(v.requester()?, budget, depth + 1)?,
            channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
            approve: v.approve()?,
        },
    };
    request.validate()?;
    Ok(request)
}

fn read_id(value: &str, budget: &mut Budget) -> Result<String> {
    valid_id(value)?;
    read_text(value, budget)
}

fn read_name(value: &str, budget: &mut Budget) -> Result<String> {
    valid_name(value)?;
    read_text(value, budget)
}

pub(super) fn write_role(role: WorkspaceRole) -> g::WorkspaceRole {
    match role {
        WorkspaceRole::Coordinator => g::WorkspaceRole::Coordinator,
    }
}

pub(super) fn read_role(role: g::WorkspaceRole) -> WorkspaceRole {
    match role {
        g::WorkspaceRole::Coordinator => WorkspaceRole::Coordinator,
    }
}

fn write_grant(
    b: &mut Builder,
    v: &RoleGrant,
    budget: &mut Budget,
) -> Result<Offset<g::RoleGrant>> {
    budget.node(1)?;
    valid_id(&v.id.0)?;
    valid_id(&v.workspace_id)?;
    valid_id(v.channel_id.as_ref())?;
    valid_name(&v.display_name)?;
    v.holder.validate()?;
    let id = write_text(b, &v.id.0, budget)?;
    let workspace = write_text(b, &v.workspace_id, budget)?;
    let holder = write_mention_binding(b, &v.holder, budget, 2)?;
    let channel = write_text(b, v.channel_id.as_ref(), budget)?;
    let display = write_text(b, &v.display_name, budget)?;
    let origin = match v.origin {
        RoleOrigin::Approval => g::RoleOrigin::Approval,
        RoleOrigin::Command => g::RoleOrigin::Command,
    };
    Ok(g::RoleGrant::create(
        b,
        id,
        workspace,
        write_role(v.role),
        holder,
        origin,
        v.granted_at_ms,
        channel,
        display,
    ))
}

fn read_grant(v: g::RoleGrantRef<'_>, budget: &mut Budget) -> Result<RoleGrant> {
    budget.node(1)?;
    Ok(RoleGrant {
        id: RoleGrantId(read_id(v.id()?, budget)?),
        workspace_id: read_id(v.workspace_id()?, budget)?,
        role: read_role(v.role()?),
        holder: read_mention_binding(v.holder()?, budget, 2)?,
        origin: match v.origin()? {
            g::RoleOrigin::Approval => RoleOrigin::Approval,
            g::RoleOrigin::Command => RoleOrigin::Command,
        },
        granted_at_ms: v.granted_at_ms()?,
        channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
        display_name: read_name(v.display_name()?, budget)?,
    })
}

fn write_approval(
    b: &mut Builder,
    v: &RoleApproval,
    budget: &mut Budget,
) -> Result<Offset<g::RoleApproval>> {
    budget.node(1)?;
    valid_id(&v.id.0)?;
    valid_id(&v.workspace_id)?;
    v.requester.validate()?;
    valid_approval(v)?;
    let id = write_text(b, &v.id.0, budget)?;
    let workspace = write_text(b, &v.workspace_id, budget)?;
    let requester = write_mention_binding(b, &v.requester, budget, 2)?;
    let participant = write_participant(b, &v.participant, budget, 2)?;
    let holder = v
        .prior_holder
        .as_ref()
        .map(|grant| write_grant(b, grant, budget))
        .transpose()?;
    let name = write_text(b, &v.workspace_name, budget)?;
    Ok(g::RoleApproval::create(
        b,
        id,
        workspace,
        write_role(v.role),
        requester,
        participant,
        holder,
        v.expires_at_ms,
        name,
        v.decision_generation,
    ))
}

fn read_approval(v: g::RoleApprovalRef<'_>, budget: &mut Budget) -> Result<RoleApproval> {
    budget.node(1)?;
    let approval = RoleApproval {
        id: RoleRequestId(read_id(v.id()?, budget)?),
        decision_generation: v.decision_generation()?,
        workspace_id: read_id(v.workspace_id()?, budget)?,
        workspace_name: read_text(v.workspace_name()?, budget)?,
        role: read_role(v.role()?),
        requester: read_mention_binding(v.requester()?, budget, 2)?,
        participant: read_participant(v.participant()?, budget, 2)?,
        prior_holder: v
            .prior_holder()?
            .map(|grant| read_grant(grant, budget))
            .transpose()?,
        expires_at_ms: v.expires_at_ms()?,
    };
    valid_approval(&approval)?;
    Ok(approval)
}

fn write_join_approval(
    b: &mut Builder,
    v: &JoinApproval,
    budget: &mut Budget,
) -> Result<Offset<g::JoinApproval>> {
    budget.node(1)?;
    v.requester.validate()?;
    valid_join_approval(v)?;
    let id = write_text(b, &v.id.0, budget)?;
    let workspace = write_text(b, &v.workspace_id, budget)?;
    let workspace_name = write_text(b, &v.workspace_name, budget)?;
    let channel = write_text(b, v.channel_id.as_ref(), budget)?;
    let channel_name = write_text(b, &v.channel_name, budget)?;
    let requester = write_mention_binding(b, &v.requester, budget, 2)?;
    let participant = write_participant(b, &v.participant, budget, 2)?;
    let reason = write_optional_text(b, v.reason.as_deref(), budget)?;
    Ok(g::JoinApproval::create(
        b,
        id,
        workspace,
        workspace_name,
        channel,
        channel_name,
        requester,
        participant,
        reason,
        v.expires_at_ms,
        v.decision_generation,
    ))
}

fn read_join_approval(v: g::JoinApprovalRef<'_>, budget: &mut Budget) -> Result<JoinApproval> {
    budget.node(1)?;
    let approval = JoinApproval {
        id: RoleRequestId(read_id(v.id()?, budget)?),
        decision_generation: v.decision_generation()?,
        workspace_id: read_id(v.workspace_id()?, budget)?,
        workspace_name: read_text(v.workspace_name()?, budget)?,
        channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
        channel_name: read_text(v.channel_name()?, budget)?,
        requester: read_mention_binding(v.requester()?, budget, 2)?,
        participant: read_participant(v.participant()?, budget, 2)?,
        reason: read_optional_text(v.reason()?, budget)?,
        expires_at_ms: v.expires_at_ms()?,
    };
    valid_join_approval(&approval)?;
    Ok(approval)
}

fn valid_join_approval(v: &JoinApproval) -> Result<()> {
    valid_prompt(v.decision_generation, &v.participant, &v.requester)?;
    valid_id(&v.id.0)?;
    valid_id(&v.workspace_id)?;
    valid_id(v.channel_id.as_ref())?;
    valid_name(&v.channel_name)?;
    v.reason.as_deref().map_or(Ok(()), valid_join_reason)
}

fn valid_prompt(
    decision_generation: u64,
    participant: &Participant,
    requester: &ChannelMentionBinding,
) -> Result<()> {
    ensure!(decision_generation != 0, "missing role decision generation");
    ensure!(
        participant.kind == ParticipantKind::Agent && participant.id == requester.participant_id,
        "role approval requester does not match its agent participant"
    );
    Ok(())
}

fn valid_approval(v: &RoleApproval) -> Result<()> {
    valid_prompt(v.decision_generation, &v.participant, &v.requester)?;
    if let Some(holder) = &v.prior_holder {
        ensure!(
            holder.workspace_id == v.workspace_id && holder.role == v.role,
            "role approval prior tenure must match its workspace and role"
        );
    }
    Ok(())
}

pub(super) fn write_response(
    b: &mut Builder,
    response: &RoleResponse,
    budget: &mut Budget,
) -> Result<UnionOffset<g::RoleResponse>> {
    budget.node(0)?;
    Ok(match response {
        RoleResponse::Activity {} => {
            let offset = g::RoleResponseActivity::create(b);
            g::RoleResponse::create_role_response_activity(b, offset)
        }
        RoleResponse::Snapshot {
            revision,
            grants,
            approvals,
            join_approvals,
        } => {
            budget.vector(grants.len(), std::mem::size_of::<RoleGrant>())?;
            budget.vector(approvals.len(), std::mem::size_of::<RoleApproval>())?;
            budget.vector(join_approvals.len(), std::mem::size_of::<JoinApproval>())?;
            let grants = grants
                .iter()
                .map(|grant| write_grant(b, grant, budget))
                .collect::<Result<Vec<_>>>()?;
            let approvals = approvals
                .iter()
                .map(|v| write_approval(b, v, budget))
                .collect::<Result<Vec<_>>>()?;
            let join_approvals = join_approvals
                .iter()
                .map(|v| write_join_approval(b, v, budget))
                .collect::<Result<Vec<_>>>()?;
            let grants = b.create_vector(&grants);
            let approvals = b.create_vector(&approvals);
            let join_approvals =
                (!join_approvals.is_empty()).then(|| b.create_vector(&join_approvals));
            let offset =
                g::RoleResponseSnapshot::create(b, *revision, grants, approvals, join_approvals);
            g::RoleResponse::create_role_response_snapshot(b, offset)
        }
        RoleResponse::Updated { grant } => {
            let grant = grant
                .as_ref()
                .map(|v| write_grant(b, v, budget))
                .transpose()?;
            let offset = g::RoleResponseUpdated::create(b, grant);
            g::RoleResponse::create_role_response_updated(b, offset)
        }
    })
}

pub(super) fn read_response(
    response: g::RoleResponseRef<'_>,
    budget: &mut Budget,
) -> Result<RoleResponse> {
    budget.node(0)?;
    Ok(match response {
        g::RoleResponseRef::RoleResponseActivity(_) => RoleResponse::Activity {},
        g::RoleResponseRef::RoleResponseSnapshot(v) => {
            let grants = v.grants()?;
            let approvals = v.approvals()?;
            budget.vector(grants.len(), std::mem::size_of::<RoleGrant>())?;
            budget.vector(approvals.len(), std::mem::size_of::<RoleApproval>())?;
            let join_approvals = v
                .join_approvals()?
                .map(|list| {
                    budget.vector(list.len(), std::mem::size_of::<JoinApproval>())?;
                    list.iter()
                        .map(|v| read_join_approval(v?, budget))
                        .collect::<Result<Vec<_>>>()
                })
                .transpose()?
                .unwrap_or_default();
            RoleResponse::Snapshot {
                revision: v.revision()?,
                grants: grants
                    .iter()
                    .map(|v| read_grant(v?, budget))
                    .collect::<Result<_>>()?,
                approvals: approvals
                    .iter()
                    .map(|v| read_approval(v?, budget))
                    .collect::<Result<_>>()?,
                join_approvals,
            }
        }
        g::RoleResponseRef::RoleResponseUpdated(v) => RoleResponse::Updated {
            grant: v.grant()?.map(|v| read_grant(v, budget)).transpose()?,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels::{MAX_ID_BYTES, ParticipantId};
    use crate::{
        ClientAuthority, Operation, PROTOCOL_VERSION, Payload, Request, Response,
        wire::{Codec, decode_request, decode_response},
    };

    #[test]
    fn registered_decision_preserves_every_fence_and_rejects_invalid_selectors() {
        let mut codec = Codec::new();
        let operation = |request| {
            Request::new(Operation::Client {
                authority: ClientAuthority {
                    client_id: "client".into(),
                    token: "private".into(),
                },
                request: Box::new(Operation::Roles { request }),
            })
        };
        let requester = crate::channels::ChannelMentionBinding {
            participant_id: ParticipantId("participant".into()),
            launch_id: "launch".into(),
            binding_generation: 8,
        };
        let decision = RoleRequest::Decide {
            request_id: RoleRequestId("request".into()),
            decision_generation: 3,
            requester: requester.clone(),
            expected_holder: Some(RoleGrantId("tenure".into())),
            approve: false,
        };
        let frame = codec.encode_request(&operation(decision.clone())).unwrap();
        let framed = crate::wire::encode_frame(crate::wire::Kind::Request, frame).unwrap();
        let header = &framed[..crate::wire::HEADER_LEN];
        let capabilities = u64::from_le_bytes(header[16..24].try_into().unwrap());
        assert_eq!(
            capabilities,
            crate::wire::SUPPORTED_CAPABILITIES
                | crate::wire::CAP_WORKSPACE_ROLES
                | super::super::framing::CAP_ROLE_DECISION_GENERATION
        );
        assert!(
            crate::wire::frame_payload_len(
                header,
                crate::wire::Kind::Request,
                crate::wire::MAX_REQUEST
            )
            .is_ok()
        );
        assert!(
            super::super::framing::frame_payload_len_with_capabilities(
                header,
                crate::wire::Kind::Request,
                crate::wire::MAX_REQUEST,
                crate::wire::SUPPORTED_CAPABILITIES | crate::wire::CAP_WORKSPACE_ROLES,
            )
            .is_err()
        );
        let Operation::Client { request, .. } = decode_request(frame).unwrap().operation else {
            panic!()
        };
        let Operation::Roles { request } = *request else {
            panic!()
        };
        assert_eq!(request, decision);
        for invalid in [
            RoleRequest::Decide {
                request_id: RoleRequestId("request".into()),
                decision_generation: 0,
                requester: requester.clone(),
                expected_holder: None,
                approve: true,
            },
            RoleRequest::Set {
                workspace_id: "x".repeat(MAX_ID_BYTES + 1),
                role: WorkspaceRole::Coordinator,
                target: None,
            },
            RoleRequest::Set {
                workspace_id: "workspace".into(),
                role: WorkspaceRole::Coordinator,
                target: Some(crate::channels::ChannelMentionBinding {
                    binding_generation: 0,
                    ..requester
                }),
            },
        ] {
            assert!(codec.encode_request(&operation(invalid)).is_err());
        }
    }

    #[test]
    fn join_decision_requires_the_join_capability_and_bounded_selectors() {
        let mut codec = Codec::new();
        let operation = |request| {
            Request::new(Operation::Client {
                authority: ClientAuthority {
                    client_id: "client".into(),
                    token: "private".into(),
                },
                request: Box::new(Operation::Roles { request }),
            })
        };
        let requester = ChannelMentionBinding {
            participant_id: ParticipantId("participant".into()),
            launch_id: "launch".into(),
            binding_generation: 8,
        };
        let join = |decision_generation, channel: String| RoleRequest::DecideJoin {
            request_id: RoleRequestId("request".into()),
            decision_generation,
            requester: requester.clone(),
            channel_id: ChannelId(channel),
            approve: true,
        };
        let decision = join(3, "channel".into());
        let frame = codec.encode_request(&operation(decision.clone())).unwrap();
        let framed = crate::wire::encode_frame(crate::wire::Kind::Request, frame).unwrap();
        let header = &framed[..crate::wire::HEADER_LEN];
        assert_eq!(
            u64::from_le_bytes(header[16..24].try_into().unwrap()),
            crate::wire::SUPPORTED_CAPABILITIES
                | crate::wire::CAP_WORKSPACE_ROLES
                | super::super::framing::CAP_CHANNEL_JOIN
        );
        assert!(
            crate::wire::frame_payload_len(
                header,
                crate::wire::Kind::Request,
                crate::wire::MAX_REQUEST
            )
            .is_ok()
        );
        assert!(
            super::super::framing::frame_payload_len_with_capabilities(
                header,
                crate::wire::Kind::Request,
                crate::wire::MAX_REQUEST,
                crate::wire::SUPPORTED_CAPABILITIES
                    | crate::wire::CAP_WORKSPACE_ROLES
                    | super::super::framing::CAP_ROLE_DECISION_GENERATION,
            )
            .is_err()
        );
        let Operation::Client { request, .. } = decode_request(frame).unwrap().operation else {
            panic!()
        };
        let Operation::Roles { request } = *request else {
            panic!()
        };
        assert_eq!(request, decision);
        for invalid in [
            join(0, "channel".into()),
            join(3, "x".repeat(MAX_ID_BYTES + 1)),
        ] {
            assert!(codec.encode_request(&operation(invalid)).is_err());
        }
    }

    #[test]
    fn replacement_snapshot_round_trips_the_displayed_approval_and_decision_fence() {
        let workspace = "workspace".to_owned();
        let role = WorkspaceRole::Coordinator;
        let requester = ChannelMentionBinding {
            participant_id: ParticipantId("candidate".into()),
            launch_id: "candidate-launch".into(),
            binding_generation: 8,
        };
        let prior_holder = RoleGrant {
            id: RoleGrantId("current-tenure".into()),
            workspace_id: workspace.clone(),
            role,
            holder: ChannelMentionBinding {
                participant_id: ParticipantId("incumbent".into()),
                launch_id: "incumbent-launch".into(),
                binding_generation: 2,
            },
            display_name: "Incumbent".into(),
            origin: RoleOrigin::Command,
            granted_at_ms: 100,
            channel_id: ChannelId("tenure-thread".into()),
        };
        let join_approval = |id: &str, reason: Option<&str>| JoinApproval {
            id: RoleRequestId(id.into()),
            decision_generation: 5,
            workspace_id: workspace.clone(),
            workspace_name: "Workspace".into(),
            channel_id: ChannelId("channel".into()),
            channel_name: "review".into(),
            participant: Participant {
                id: requester.participant_id.clone(),
                kind: ParticipantKind::Agent,
                display_name: "Candidate".into(),
            },
            requester: requester.clone(),
            reason: reason.map(Into::into),
            expires_at_ms: 260,
        };
        let join_approvals = vec![
            join_approval("join-with-reason", Some("Review the plan")),
            join_approval("join-without-reason", None),
        ];
        let expected = RoleResponse::Snapshot {
            revision: 11,
            grants: vec![prior_holder.clone()],
            approvals: vec![RoleApproval {
                id: RoleRequestId("queued-request".into()),
                decision_generation: 4,
                workspace_id: workspace,
                role,
                participant: crate::channels::Participant {
                    id: requester.participant_id.clone(),
                    kind: ParticipantKind::Agent,
                    display_name: "Candidate".into(),
                },
                requester,
                prior_holder: Some(prior_holder),
                expires_at_ms: 250,
                workspace_name: "Workspace".into(),
            }],
            join_approvals,
        };
        let empty = RoleResponse::Snapshot {
            revision: 12,
            grants: Vec::new(),
            approvals: Vec::new(),
            join_approvals: Vec::new(),
        };
        let mut codec = Codec::new();
        for expected in [expected, empty] {
            let bytes = codec
                .encode_response(&Response {
                    version: PROTOCOL_VERSION,
                    ok: true,
                    result: Some(Payload::Roles(expected.clone())),
                    error: None,
                    failure: None,
                })
                .unwrap();
            let Some(Payload::Roles(decoded)) = decode_response(bytes).unwrap().result else {
                panic!("approval snapshot lost its role payload");
            };
            assert_eq!(decoded, expected);
        }
    }
}
