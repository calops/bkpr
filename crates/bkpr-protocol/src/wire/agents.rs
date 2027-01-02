use super::{Budget, generated::native_wire as g};
use crate::channels::{ChannelId, MessageId, valid_id};
use crate::*;
use anyhow::Result;
use planus::{Builder, UnionOffset};

use super::operations::{read_operation, write_operation};
use super::types::*;

pub(super) fn write_agent_request(
    builder: &mut Builder,
    value: &AgentRequest,
    budget: &mut Budget,
    depth: usize,
) -> Result<UnionOffset<g::AgentRequest>> {
    budget.node(depth)?;
    Ok(match value {
        AgentRequest::Whoami { detail } => {
            let offset = g::AgentRequestWhoami::create(builder, *detail);
            g::AgentRequest::create_agent_request_whoami(builder, offset)
        }
        AgentRequest::Control {
            request,
            scope,
            reply,
        } => {
            let request = write_operation(builder, request, budget, depth + 1)?;
            let scope = write_agent_scope(*scope);
            let reply = match reply {
                control::ControlReply::Receipt => g::ControlReply::Receipt,
                control::ControlReply::Full => g::ControlReply::Full,
            };
            let offset = g::AgentRequestControl::create(builder, request, scope, reply);
            g::AgentRequest::create_agent_request_control(builder, offset)
        }
        AgentRequest::SetTitle { title } => {
            let title = {
                budget.bytes(title.len())?;
                builder.create_string(title.as_str())
            };
            let offset = g::AgentRequestSetTitle::create(builder, title);
            g::AgentRequest::create_agent_request_set_title(builder, offset)
        }
        AgentRequest::DiscoverAgents {
            scope,
            detail,
            launch_id,
            pane_id,
            after,
            limit,
        } => {
            let scope = write_agent_scope(*scope);
            let launch_id = write_optional_text(builder, launch_id.as_deref(), budget)?;
            let pane_id = write_optional_text(builder, pane_id.as_deref(), budget)?;
            let after = write_optional_text(builder, after.as_deref(), budget)?;
            let limit = write_optional_usize(builder, *limit, budget, depth + 1)?;
            let offset = g::AgentRequestDiscoverAgents::create(
                builder, scope, *detail, launch_id, pane_id, after, limit,
            );
            g::AgentRequest::create_agent_request_discover_agents(builder, offset)
        }
        AgentRequest::ReceiverRegister {
            session_id,
            mode,
            pid,
        } => {
            let session_id = {
                budget.bytes(session_id.len())?;
                builder.create_string(session_id.as_str())
            };
            let mode = write_agent_receiver_mode(*mode);
            let pid = *pid;
            let offset = g::AgentRequestReceiverRegister::create(builder, session_id, mode, pid);
            g::AgentRequest::create_agent_request_receiver_register(builder, offset)
        }
        AgentRequest::ReceiverSubscribe {
            receiver_id,
            wait_ms,
        } => {
            let receiver_id = {
                budget.bytes(receiver_id.len())?;
                builder.create_string(receiver_id.as_str())
            };
            let wait_ms = *wait_ms;
            let offset = g::AgentRequestReceiverSubscribe::create(builder, receiver_id, wait_ms);
            g::AgentRequest::create_agent_request_receiver_subscribe(builder, offset)
        }
        AgentRequest::WakeValidate {
            receiver_id,
            notification_id,
            generation,
        } => {
            let receiver_id = {
                budget.bytes(receiver_id.len())?;
                builder.create_string(receiver_id.as_str())
            };
            let notification_id = {
                budget.bytes(notification_id.len())?;
                builder.create_string(notification_id.as_str())
            };
            let generation = *generation;
            let offset = g::AgentRequestWakeValidate::create(
                builder,
                receiver_id,
                notification_id,
                generation,
            );
            g::AgentRequest::create_agent_request_wake_validate(builder, offset)
        }
        AgentRequest::WakeOutcome {
            receiver_id,
            notification_id,
            generation,
            outcome,
        } => {
            let receiver_id = {
                budget.bytes(receiver_id.len())?;
                builder.create_string(receiver_id.as_str())
            };
            let notification_id = {
                budget.bytes(notification_id.len())?;
                builder.create_string(notification_id.as_str())
            };
            let generation = *generation;
            let outcome = write_agent_wake_outcome(builder, outcome, budget, depth + 1)?;
            let offset = g::AgentRequestWakeOutcome::create(
                builder,
                receiver_id,
                notification_id,
                generation,
                outcome,
            );
            g::AgentRequest::create_agent_request_wake_outcome(builder, offset)
        }
        AgentRequest::Channels { request } => {
            let request = super::channels::write_request(builder, request, budget, depth + 1)?;
            let offset = g::AgentRequestChannels::create(builder, request);
            g::AgentRequest::create_agent_request_channels(builder, offset)
        }
        AgentRequest::ChannelWake {
            batch_id,
            max_body_bytes,
            include_source,
        } => {
            let batch_id = write_channel_identity(builder, batch_id, budget)?;
            let max_body_bytes = max_body_bytes
                .map(|value| {
                    budget.node(depth + 1)?;
                    validate_channel_wake_body_bytes(value)?;
                    Ok::<_, anyhow::Error>(g::OptionalU32::create(builder, value))
                })
                .transpose()?;
            let offset = g::AgentRequestChannelWake::create(
                builder,
                batch_id,
                max_body_bytes,
                *include_source,
            );
            g::AgentRequest::create_agent_request_channel_wake(builder, offset)
        }
        AgentRequest::ChannelRead {
            channel_id,
            message_id,
            offset,
            max_bytes,
        } => {
            let channel_id = write_channel_identity(builder, channel_id.as_ref(), budget)?;
            let message_id = write_channel_identity(builder, message_id.as_ref(), budget)?;
            let table = g::AgentRequestChannelRead::create(
                builder, channel_id, message_id, *offset, *max_bytes,
            );
            g::AgentRequest::create_agent_request_channel_read(builder, table)
        }
        AgentRequest::ChannelDirectPost { launch_id, post } => {
            post.validate()?;
            let launch_id = write_channel_identity(builder, launch_id, budget)?;
            let post = super::channels::write_post(builder, post, budget, depth + 1)?;
            let table = g::AgentRequestChannelDirectPost::create(builder, launch_id, post);
            g::AgentRequest::create_agent_request_channel_direct_post(builder, table)
        }
        AgentRequest::ChannelAck {
            channel_id,
            message_id,
        } => {
            let channel_id = write_channel_identity(builder, channel_id.as_ref(), budget)?;
            let message_id = write_channel_identity(builder, message_id.as_ref(), budget)?;
            let table = g::AgentRequestChannelAck::create(builder, channel_id, message_id);
            g::AgentRequest::create_agent_request_channel_ack(builder, table)
        }
        AgentRequest::RoleRequest { role } => {
            let table =
                g::AgentRequestRoleRequest::create(builder, super::roles::write_role(*role));
            g::AgentRequest::create_agent_request_role_request(builder, table)
        }
        AgentRequest::RoleRelease { role, grant_id } => {
            let id = write_channel_identity(builder, &grant_id.0, budget)?;
            let table =
                g::AgentRequestRoleRelease::create(builder, super::roles::write_role(*role), id);
            g::AgentRequest::create_agent_request_role_release(builder, table)
        }
        AgentRequest::RoleStatus { role } => {
            let table = g::AgentRequestRoleStatus::create(builder, super::roles::write_role(*role));
            g::AgentRequest::create_agent_request_role_status(builder, table)
        }
        AgentRequest::Display { request } => {
            let request = super::display::write_request(builder, request, budget, depth + 1)?;
            let table = g::AgentRequestDisplay::create(builder, request);
            g::AgentRequest::create_agent_request_display(builder, table)
        }
        AgentRequest::ChannelJoin { channel_id, reason } => {
            let channel_id = write_channel_identity(builder, channel_id.as_ref(), budget)?;
            if let Some(reason) = reason {
                crate::roles::valid_join_reason(reason)?;
            }
            let reason = write_optional_text(builder, reason.as_deref(), budget)?;
            let table = g::AgentRequestChannelJoin::create(builder, channel_id, reason);
            g::AgentRequest::create_agent_request_channel_join(builder, table)
        }
    })
}

pub(super) fn read_agent_request(
    value: g::AgentRequestRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<AgentRequest> {
    budget.node(depth)?;
    Ok(match value {
        g::AgentRequestRef::AgentRequestWhoami(value) => AgentRequest::Whoami {
            detail: value.detail()?,
        },
        g::AgentRequestRef::AgentRequestControl(value) => AgentRequest::Control {
            request: Box::new(read_operation(value.request()?, budget, depth + 1)?),
            scope: read_agent_scope(value.scope()?),
            reply: match value.reply()? {
                g::ControlReply::Receipt => control::ControlReply::Receipt,
                g::ControlReply::Full => control::ControlReply::Full,
            },
        },
        g::AgentRequestRef::AgentRequestSetTitle(value) => AgentRequest::SetTitle {
            title: {
                let text = value.title()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
        },
        g::AgentRequestRef::AgentRequestDiscoverAgents(value) => AgentRequest::DiscoverAgents {
            scope: read_agent_scope(value.scope()?),
            detail: value.detail()?,
            launch_id: read_optional_text(value.launch_id()?, budget)?,
            pane_id: read_optional_text(value.pane_id()?, budget)?,
            after: read_optional_text(value.after()?, budget)?,
            limit: read_optional_usize(value.limit()?, budget, depth + 1)?,
        },
        g::AgentRequestRef::AgentRequestSendMessage(_)
        | g::AgentRequestRef::AgentRequestReadInbox(_)
        | g::AgentRequestRef::AgentRequestReadMessage(_)
        | g::AgentRequestRef::AgentRequestAckMessage(_)
        | g::AgentRequestRef::AgentRequestInspectOutbox(_) => {
            anyhow::bail!("retired agent messaging request")
        }
        g::AgentRequestRef::AgentRequestReceiverRegister(value) => AgentRequest::ReceiverRegister {
            session_id: {
                let text = value.session_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            mode: read_agent_receiver_mode(value.mode()?),
            pid: value.pid()?,
        },
        g::AgentRequestRef::AgentRequestReceiverSubscribe(value) => {
            AgentRequest::ReceiverSubscribe {
                receiver_id: {
                    let text = value.receiver_id()?;
                    budget.bytes(text.len())?;
                    text.to_owned()
                },
                wait_ms: value.wait_ms()?,
            }
        }
        g::AgentRequestRef::AgentRequestWakeValidate(value) => AgentRequest::WakeValidate {
            receiver_id: {
                let text = value.receiver_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            notification_id: {
                let text = value.notification_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            generation: value.generation()?,
        },
        g::AgentRequestRef::AgentRequestWakeOutcome(value) => AgentRequest::WakeOutcome {
            receiver_id: {
                let text = value.receiver_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            notification_id: {
                let text = value.notification_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            generation: value.generation()?,
            outcome: read_agent_wake_outcome(value.outcome()?, budget, depth + 1)?,
        },
        g::AgentRequestRef::AgentRequestChannels(value) => AgentRequest::Channels {
            request: Box::new(super::channels::read_request(
                value.request()?,
                budget,
                depth + 1,
            )?),
        },
        g::AgentRequestRef::AgentRequestChannelWake(value) => AgentRequest::ChannelWake {
            batch_id: read_channel_identity(value.batch_id()?, budget)?,
            max_body_bytes: value
                .max_body_bytes()?
                .map(|value| {
                    budget.node(depth + 1)?;
                    let bytes = value.value()?;
                    validate_channel_wake_body_bytes(bytes)?;
                    Ok::<_, anyhow::Error>(bytes)
                })
                .transpose()?,
            include_source: value.include_source()?,
        },
        g::AgentRequestRef::AgentRequestChannelRead(value) => AgentRequest::ChannelRead {
            channel_id: ChannelId(read_channel_identity(value.channel_id()?, budget)?),
            message_id: MessageId(read_channel_identity(value.message_id()?, budget)?),
            offset: value.offset()?,
            max_bytes: value.max_bytes()?,
        },
        g::AgentRequestRef::AgentRequestChannelDirectPost(value) => {
            let launch_id = read_channel_identity(value.launch_id()?, budget)?;
            let post = super::channels::read_post(value.post()?, budget, depth + 1)?;
            post.validate()?;
            AgentRequest::ChannelDirectPost {
                launch_id,
                post: Box::new(post),
            }
        }
        g::AgentRequestRef::AgentRequestChannelAck(value) => AgentRequest::ChannelAck {
            channel_id: ChannelId(read_channel_identity(value.channel_id()?, budget)?),
            message_id: MessageId(read_channel_identity(value.message_id()?, budget)?),
        },
        g::AgentRequestRef::AgentRequestRoleRequest(v) => AgentRequest::RoleRequest {
            role: super::roles::read_role(v.role()?),
        },
        g::AgentRequestRef::AgentRequestRoleRelease(v) => AgentRequest::RoleRelease {
            role: super::roles::read_role(v.role()?),
            grant_id: crate::roles::RoleGrantId(read_channel_identity(v.grant_id()?, budget)?),
        },
        g::AgentRequestRef::AgentRequestRoleStatus(v) => AgentRequest::RoleStatus {
            role: super::roles::read_role(v.role()?),
        },
        g::AgentRequestRef::AgentRequestDisplay(value) => AgentRequest::Display {
            request: Box::new(super::display::read_request(
                value.request()?,
                budget,
                depth + 1,
            )?),
        },
        g::AgentRequestRef::AgentRequestChannelJoin(value) => {
            let channel_id = ChannelId(read_channel_identity(value.channel_id()?, budget)?);
            let reason = read_optional_text(value.reason()?, budget)?;
            if let Some(reason) = &reason {
                crate::roles::valid_join_reason(reason)?;
            }
            AgentRequest::ChannelJoin { channel_id, reason }
        }
    })
}

fn validate_channel_wake_body_bytes(value: u32) -> Result<()> {
    anyhow::ensure!(
        (4..=4096).contains(&value),
        "max_body_bytes must be 4 through 4096"
    );
    Ok(())
}

fn write_channel_identity(
    builder: &mut Builder,
    value: &str,
    budget: &mut Budget,
) -> Result<planus::Offset<str>> {
    valid_id(value)?;
    write_text(builder, value, budget)
}

fn read_channel_identity(value: &str, budget: &mut Budget) -> Result<String> {
    valid_id(value)?;
    read_text(value, budget)
}

pub(super) fn write_agent_wake_outcome(
    builder: &mut Builder,
    value: &AgentWakeOutcome,
    budget: &mut Budget,
    depth: usize,
) -> Result<UnionOffset<g::AgentWakeOutcome>> {
    budget.node(depth)?;
    Ok(match value {
        AgentWakeOutcome::Accepted => {
            let offset = g::AgentWakeOutcomeAccepted::create(builder);
            g::AgentWakeOutcome::create_agent_wake_outcome_accepted(builder, offset)
        }
        AgentWakeOutcome::Failed { reason } => {
            let reason = {
                budget.bytes(reason.len())?;
                builder.create_string(reason.as_str())
            };
            let offset = g::AgentWakeOutcomeFailed::create(builder, reason);
            g::AgentWakeOutcome::create_agent_wake_outcome_failed(builder, offset)
        }
        AgentWakeOutcome::Unknown { reason } => {
            let reason = {
                budget.bytes(reason.len())?;
                builder.create_string(reason.as_str())
            };
            let offset = g::AgentWakeOutcomeUnknown::create(builder, reason);
            g::AgentWakeOutcome::create_agent_wake_outcome_unknown(builder, offset)
        }
    })
}

pub(super) fn read_agent_wake_outcome(
    value: g::AgentWakeOutcomeRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<AgentWakeOutcome> {
    budget.node(depth)?;
    Ok(match value {
        g::AgentWakeOutcomeRef::AgentWakeOutcomeAccepted(_value) => AgentWakeOutcome::Accepted,
        g::AgentWakeOutcomeRef::AgentWakeOutcomeFailed(value) => AgentWakeOutcome::Failed {
            reason: {
                let text = value.reason()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
        },
        g::AgentWakeOutcomeRef::AgentWakeOutcomeUnknown(value) => AgentWakeOutcome::Unknown {
            reason: {
                let text = value.reason()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
        },
    })
}
