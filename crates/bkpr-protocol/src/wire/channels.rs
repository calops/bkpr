use super::paths::{path_bytes, path_ref};
use super::types::{
    read_harness_kind, read_model, read_text, write_harness_kind, write_model, write_optional_text,
    write_text,
};
use super::{Budget, generated::native_wire as g, retain_binary};
use crate::channels::*;
use anyhow::{Result, ensure};
use planus::{Builder, Offset, UnionOffset, Vector};

mod questions;

macro_rules! wire_enum {
    ($name:ident { $($case:ident),+ $(,)? }) => {
        impl From<$name> for g::$name {
            fn from(value: $name) -> Self {
                match value { $($name::$case => Self::$case),+ }
            }
        }
        impl From<g::$name> for $name {
            fn from(value: g::$name) -> Self {
                match value { $(g::$name::$case => Self::$case),+ }
            }
        }
    };
}

wire_enum!(MembershipMode {
    Explicit,
    WorkspaceWide
});
wire_enum!(WakePolicy {
    All,
    AddressedOrAll,
    AddressedOnly,
    None,
    CoordinatorFirst
});
wire_enum!(ParticipantKind {
    User,
    Agent,
    System
});
wire_enum!(PostIntent {
    Note,
    Question,
    Report
});
wire_enum!(AttachmentMediaType { Png, File });
wire_enum!(ChannelChangeKind {
    Post,
    Settings,
    Membership,
    ReadPosition,
    Question
});
wire_enum!(QuestionKind {
    One,
    Many,
    YesNo,
    Text
});

pub(super) fn read_operation(
    value: g::OperationChannelsRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<ChannelRequest> {
    let request = value.request()?;
    if !value.supports_coordinator_first()? {
        use g::ChannelRequestRef as R;
        let requires_support = match request {
            R::ChannelRequestList(_)
            | R::ChannelRequestCatalogSnapshot(_)
            | R::ChannelRequestCatalogSubscribe(_)
            | R::ChannelRequestSetSettings(_)
            | R::ChannelRequestSetMembership(_)
            | R::ChannelRequestInviteUser(_) => true,
            R::ChannelRequestCreate(create) => {
                let settings = create.settings()?;
                settings.user_wake()? == g::WakePolicy::CoordinatorFirst
                    || settings.agent_wake()? == g::WakePolicy::CoordinatorFirst
            }
            _ => false,
        };
        ensure!(
            !requires_support,
            "upgrade the Bkpr client for Coordinator first channel settings"
        );
    }
    // A settings write replaces every field, so an unaware client would clear these.
    ensure!(
        value.supports_agent_post_defaults()?
            || !matches!(request, g::ChannelRequestRef::ChannelRequestSetSettings(_)),
        "upgrade the Bkpr client to change channel settings"
    );
    read_request(request, budget, depth)
}

pub(super) fn write_request(
    b: &mut Builder,
    request: &ChannelRequest,
    budget: &mut Budget,
    depth: usize,
) -> Result<UnionOffset<g::ChannelRequest>> {
    use g::ChannelRequest as G;
    request.validate()?;
    budget.node(depth)?;
    let depth = depth + 1;
    Ok(match request {
        ChannelRequest::List {
            workspace_id,
            after,
            limit,
        } => {
            let workspace = write_text(b, workspace_id, budget)?;
            let after = write_optional_id(b, after.as_ref(), budget)?;
            let offset = g::ChannelRequestList::create(b, workspace, after, *limit);
            G::create_channel_request_list(b, offset)
        }
        ChannelRequest::ListArchivedWorkspaces { after, limit } => {
            let after = write_optional_id(b, after.as_ref(), budget)?;
            let offset = g::ChannelRequestListArchivedWorkspaces::create(b, after, *limit);
            G::create_channel_request_list_archived_workspaces(b, offset)
        }
        ChannelRequest::ListMembers {
            channel_id,
            after,
            limit,
        } => {
            let channel = write_text(b, channel_id.as_ref(), budget)?;
            let after = write_optional_id(b, after.as_ref(), budget)?;
            let offset = g::ChannelRequestListMembers::create(b, channel, after, *limit);
            G::create_channel_request_list_members(b, offset)
        }
        ChannelRequest::ListExplicitMembers {
            channel_id,
            after,
            limit,
        } => {
            let channel = write_text(b, channel_id.as_ref(), budget)?;
            let after = write_optional_id(b, after.as_ref(), budget)?;
            let offset = g::ChannelRequestListExplicitMembers::create(b, channel, after, *limit);
            G::create_channel_request_list_explicit_members(b, offset)
        }
        ChannelRequest::UserRoster {
            workspace_id,
            channel_id,
            after,
            limit,
        } => {
            let workspace = write_text(b, workspace_id, budget)?;
            let channel = write_optional_id(b, channel_id.as_ref(), budget)?;
            let after = write_optional_id(b, after.as_ref(), budget)?;
            let offset = g::ChannelRequestUserRoster::create(b, workspace, channel, after, *limit);
            G::create_channel_request_user_roster(b, offset)
        }
        ChannelRequest::Create {
            workspace_id,
            name,
            membership,
            members,
            settings,
        } => {
            let workspace = write_text(b, workspace_id, budget)?;
            let name = write_text(b, name, budget)?;
            let members = write_ids(b, members, budget)?;
            let settings = write_settings(b, *settings, budget, depth)?;
            let offset = g::ChannelRequestCreate::create(
                b,
                workspace,
                name,
                g::MembershipMode::from(*membership),
                members,
                settings,
            );
            G::create_channel_request_create(b, offset)
        }
        ChannelRequest::SetSettings {
            channel_id,
            settings,
        } => {
            let channel = write_text(b, channel_id.as_ref(), budget)?;
            let settings = write_settings(b, *settings, budget, depth)?;
            let offset = g::ChannelRequestSetSettings::create(b, channel, settings);
            G::create_channel_request_set_settings(b, offset)
        }
        ChannelRequest::SetMembership {
            channel_id,
            membership,
            members,
        } => {
            let channel = write_text(b, channel_id.as_ref(), budget)?;
            let members = write_ids(b, members, budget)?;
            let offset = g::ChannelRequestSetMembership::create(
                b,
                channel,
                g::MembershipMode::from(*membership),
                members,
            );
            G::create_channel_request_set_membership(b, offset)
        }
        ChannelRequest::InviteUser { channel_id, target } => {
            let channel = write_text(b, channel_id.as_ref(), budget)?;
            let target = write_mention_binding(b, target, budget, depth)?;
            let offset = g::ChannelRequestInviteUser::create(b, channel, target);
            G::create_channel_request_invite_user(b, offset)
        }
        ChannelRequest::Post { channel_id, post } => {
            let channel = write_text(b, channel_id.as_ref(), budget)?;
            let post = write_post(b, post, budget, depth)?;
            let offset = g::ChannelRequestPost::create(b, channel, post);
            G::create_channel_request_post(b, offset)
        }
        ChannelRequest::PostUser {
            channel_id,
            post,
            bindings,
        }
        | ChannelRequest::PostUserWithCoordinator {
            channel_id,
            post,
            bindings,
            ..
        } => {
            let channel = write_text(b, channel_id.as_ref(), budget)?;
            let post = write_post(b, post, budget, depth)?;
            let bindings = write_vector(b, bindings, budget, |b, binding, budget| {
                write_mention_binding(b, binding, budget, depth)
            })?;
            if let ChannelRequest::PostUserWithCoordinator {
                coordinator_grant_id,
                ..
            } = request
            {
                let grant = write_text(b, &coordinator_grant_id.0, budget)?;
                let offset = g::ChannelRequestPostUserWithCoordinator::create(
                    b, channel, post, bindings, grant,
                );
                G::create_channel_request_post_user_with_coordinator(b, offset)
            } else {
                let offset = g::ChannelRequestPostUser::create(b, channel, post, bindings);
                G::create_channel_request_post_user(b, offset)
            }
        }
        ChannelRequest::History {
            channel_id,
            before,
            after,
            limit,
            supports_file_attachments,
            supports_attachment_spans,
            supports_events,
            supports_questions,
        } => {
            let channel = write_text(b, channel_id.as_ref(), budget)?;
            let before = write_optional_sequence(b, *before, budget, depth)?;
            let after = write_optional_sequence(b, *after, budget, depth)?;
            let offset = g::ChannelRequestHistory::create(
                b,
                channel,
                before,
                *limit,
                after,
                *supports_file_attachments,
                *supports_attachment_spans,
                *supports_events,
                *supports_questions,
            );
            G::create_channel_request_history(b, offset)
        }
        ChannelRequest::Read {
            channel_id,
            message_id,
            supports_file_attachments,
            supports_attachment_spans,
            supports_events,
            supports_questions,
        } => {
            let channel = write_text(b, channel_id.as_ref(), budget)?;
            let message = write_text(b, message_id.as_ref(), budget)?;
            let offset = g::ChannelRequestRead::create(
                b,
                channel,
                message,
                *supports_file_attachments,
                *supports_attachment_spans,
                *supports_events,
                *supports_questions,
            );
            G::create_channel_request_read(b, offset)
        }
        ChannelRequest::MarkRead {
            channel_id,
            through,
        } => {
            let channel = write_text(b, channel_id.as_ref(), budget)?;
            let offset = g::ChannelRequestMarkRead::create(b, channel, *through);
            G::create_channel_request_mark_read(b, offset)
        }
        ChannelRequest::Subscribe {
            channel_id,
            after,
            limit,
            wait_ms,
            supports_questions,
        } => {
            let channel = write_text(b, channel_id.as_ref(), budget)?;
            let after = after
                .as_ref()
                .map(|value| write_cursor(b, value, budget, depth))
                .transpose()?;
            let offset = g::ChannelRequestSubscribe::create(
                b,
                channel,
                after,
                *limit,
                *wait_ms,
                *supports_questions,
            );
            G::create_channel_request_subscribe(b, offset)
        }
        ChannelRequest::UploadAttachment { channel_id, upload } => {
            let channel = write_text(b, channel_id.as_ref(), budget)?;
            let alt = write_optional_text(b, upload.alt_text.as_deref(), budget)?;
            budget.bytes(upload.bytes.len())?;
            let bytes = b.create_vector(upload.bytes.as_slice());
            let offset = g::ChannelRequestUploadAttachment::create(
                b,
                channel,
                g::AttachmentMediaType::from(upload.media_type),
                alt,
                bytes,
            );
            G::create_channel_request_upload_attachment(b, offset)
        }
        ChannelRequest::GetAttachmentThumbnail {
            channel_id,
            attachment_id,
        } => {
            let channel = write_text(b, channel_id.as_ref(), budget)?;
            let attachment = write_text(b, attachment_id.as_ref(), budget)?;
            let offset = g::ChannelRequestGetAttachmentThumbnail::create(b, channel, attachment);
            G::create_channel_request_get_attachment_thumbnail(b, offset)
        }
        ChannelRequest::ResolveQuestion {
            channel_id,
            message_id,
            idempotency_key,
            action,
        } => {
            let channel = write_text(b, channel_id.as_ref(), budget)?;
            let message = write_text(b, message_id.as_ref(), budget)?;
            let key = write_text(b, idempotency_key, budget)?;
            let action = questions::write_action(b, action, budget, depth)?;
            let offset = g::ChannelRequestResolveQuestion::create(b, channel, message, key, action);
            G::create_channel_request_resolve_question(b, offset)
        }
        ChannelRequest::GetAttachment {
            channel_id,
            attachment_id,
        } => {
            let channel = write_text(b, channel_id.as_ref(), budget)?;
            let attachment = write_text(b, attachment_id.as_ref(), budget)?;
            let offset = g::ChannelRequestGetAttachment::create(b, channel, attachment);
            G::create_channel_request_get_attachment(b, offset)
        }
        ChannelRequest::ResolveAttachment {
            channel_id,
            attachment_id,
        } => {
            let channel = write_text(b, channel_id.as_ref(), budget)?;
            let attachment = write_text(b, attachment_id.as_ref(), budget)?;
            let offset = g::ChannelRequestResolveAttachment::create(b, channel, attachment);
            G::create_channel_request_resolve_attachment(b, offset)
        }
        ChannelRequest::CatalogSnapshot { after, limit } => {
            let after = after
                .as_ref()
                .map(|page| write_catalog_page(b, page, budget, depth))
                .transpose()?;
            let offset = g::ChannelRequestCatalogSnapshot::create(b, after, *limit);
            G::create_channel_request_catalog_snapshot(b, offset)
        }
        ChannelRequest::CatalogSubscribe {
            after,
            limit,
            wait_ms,
        } => {
            let after = write_catalog_cursor(b, after, budget, depth)?;
            let offset = g::ChannelRequestCatalogSubscribe::create(b, after, *limit, *wait_ms);
            G::create_channel_request_catalog_subscribe(b, offset)
        }
        ChannelRequest::BeginFile {
            channel_id,
            key,
            spec,
        } => {
            let channel = write_text(b, channel_id.as_ref(), budget)?;
            let key = write_text(b, key, budget)?;
            budget.node(depth)?;
            let display_name = write_text(b, &spec.display_name, budget)?;
            let mime_type = write_text(b, &spec.mime_type, budget)?;
            let alt = write_optional_text(b, spec.alt_text.as_deref(), budget)?;
            let spec = g::AttachmentFileSpec::create(
                b,
                display_name,
                mime_type,
                spec.byte_len,
                spec.download_only,
                alt,
            );
            let offset = g::ChannelRequestBeginFile::create(b, channel, key, spec);
            G::create_channel_request_begin_file(b, offset)
        }
        ChannelRequest::FileStatus { channel_id, key } => {
            let channel = write_text(b, channel_id.as_ref(), budget)?;
            let key = write_text(b, key, budget)?;
            let offset = g::ChannelRequestFileStatus::create(b, channel, key);
            G::create_channel_request_file_status(b, offset)
        }
        ChannelRequest::ReadFile {
            channel_id,
            attachment_id,
        } => {
            let channel = write_text(b, channel_id.as_ref(), budget)?;
            let attachment = write_text(b, attachment_id.as_ref(), budget)?;
            let offset = g::ChannelRequestReadFile::create(b, channel, attachment);
            G::create_channel_request_read_file(b, offset)
        }
    })
}

pub(super) fn read_request(
    value: g::ChannelRequestRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<ChannelRequest> {
    use g::ChannelRequestRef as R;
    budget.node(depth)?;
    let depth = depth + 1;
    let request = match value {
        R::ChannelRequestList(v) => ChannelRequest::List {
            workspace_id: read_id(v.workspace_id()?, budget)?,
            after: read_optional_id(v.after()?, ChannelId, budget)?,
            limit: v.limit()?,
        },
        R::ChannelRequestListArchivedWorkspaces(v) => ChannelRequest::ListArchivedWorkspaces {
            after: read_optional_id(v.after()?, std::convert::identity, budget)?,
            limit: v.limit()?,
        },
        R::ChannelRequestListMembers(v) => ChannelRequest::ListMembers {
            channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
            after: read_optional_id(v.after()?, ParticipantId, budget)?,
            limit: v.limit()?,
        },
        R::ChannelRequestListExplicitMembers(v) => ChannelRequest::ListExplicitMembers {
            channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
            after: read_optional_id(v.after()?, ParticipantId, budget)?,
            limit: v.limit()?,
        },
        R::ChannelRequestUserRoster(v) => ChannelRequest::UserRoster {
            workspace_id: read_id(v.workspace_id()?, budget)?,
            channel_id: read_optional_id(v.channel_id()?, ChannelId, budget)?,
            after: read_optional_id(v.after()?, ParticipantId, budget)?,
            limit: v.limit()?,
        },
        R::ChannelRequestCreate(v) => ChannelRequest::Create {
            workspace_id: read_id(v.workspace_id()?, budget)?,
            name: read_name(v.name()?, budget)?,
            membership: v.membership()?.into(),
            members: read_ids(v.members()?, MAX_MEMBERS, ParticipantId, budget)?,
            settings: read_settings(v.settings()?, budget, depth)?,
        },
        R::ChannelRequestSetSettings(v) => ChannelRequest::SetSettings {
            channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
            settings: read_settings(v.settings()?, budget, depth)?,
        },
        R::ChannelRequestSetMembership(v) => ChannelRequest::SetMembership {
            channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
            membership: v.membership()?.into(),
            members: read_ids(v.members()?, MAX_MEMBERS, ParticipantId, budget)?,
        },
        R::ChannelRequestInviteUser(v) => ChannelRequest::InviteUser {
            channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
            target: read_mention_binding(v.target()?, budget, depth)?,
        },
        R::ChannelRequestPost(v) => ChannelRequest::Post {
            channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
            post: read_post(v.post()?, budget, depth)?,
        },
        R::ChannelRequestPostUser(v) => ChannelRequest::PostUser {
            channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
            post: read_post(v.post()?, budget, depth)?,
            bindings: read_vector(v.bindings()?, MAX_MENTIONS, budget, |value, budget| {
                read_mention_binding(value, budget, depth)
            })?,
        },
        R::ChannelRequestPostUserWithCoordinator(v) => ChannelRequest::PostUserWithCoordinator {
            channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
            post: read_post(v.post()?, budget, depth)?,
            bindings: read_vector(v.bindings()?, MAX_MENTIONS, budget, |value, budget| {
                read_mention_binding(value, budget, depth)
            })?,
            coordinator_grant_id: crate::roles::RoleGrantId(read_id(
                v.coordinator_grant_id()?,
                budget,
            )?),
        },
        R::ChannelRequestHistory(v) => ChannelRequest::History {
            channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
            before: read_optional_sequence(v.before()?, budget, depth)?,
            after: read_optional_sequence(v.after()?, budget, depth)?,
            limit: v.limit()?,
            supports_file_attachments: v.supports_file_attachments()?,
            supports_attachment_spans: v.supports_attachment_spans()?,
            supports_events: v.supports_events()?,
            supports_questions: v.supports_questions()?,
        },
        R::ChannelRequestRead(v) => ChannelRequest::Read {
            channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
            message_id: MessageId(read_id(v.message_id()?, budget)?),
            supports_file_attachments: v.supports_file_attachments()?,
            supports_attachment_spans: v.supports_attachment_spans()?,
            supports_events: v.supports_events()?,
            supports_questions: v.supports_questions()?,
        },
        R::ChannelRequestMarkRead(v) => ChannelRequest::MarkRead {
            channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
            through: v.through()?,
        },
        R::ChannelRequestSubscribe(v) => ChannelRequest::Subscribe {
            channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
            after: v
                .after()?
                .map(|value| read_cursor(value, budget, depth))
                .transpose()?,
            limit: v.limit()?,
            wait_ms: v.wait_ms()?,
            supports_questions: v.supports_questions()?,
        },
        R::ChannelRequestUploadAttachment(v) => {
            let channel_id = ChannelId(read_id(v.channel_id()?, budget)?);
            let media_type = v.media_type()?.into();
            valid_png_attachment(media_type)?;
            let alt_text = read_alt(v.alt_text()?, budget)?;
            let bytes = v.bytes()?;
            valid_attachment_size(bytes.len())?;
            budget.bytes(bytes.len())?;
            ChannelRequest::UploadAttachment {
                channel_id,
                upload: AttachmentUpload {
                    media_type,
                    alt_text,
                    bytes: bytes.to_vec(),
                },
            }
        }
        R::ChannelRequestGetAttachmentThumbnail(v) => ChannelRequest::GetAttachmentThumbnail {
            channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
            attachment_id: AttachmentId(read_id(v.attachment_id()?, budget)?),
        },
        R::ChannelRequestResolveQuestion(v) => ChannelRequest::ResolveQuestion {
            channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
            message_id: MessageId(read_id(v.message_id()?, budget)?),
            idempotency_key: read_id(v.idempotency_key()?, budget)?,
            action: questions::read_action(v.action()?, budget, depth)?,
        },
        R::ChannelRequestGetAttachment(v) => ChannelRequest::GetAttachment {
            channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
            attachment_id: AttachmentId(read_id(v.attachment_id()?, budget)?),
        },
        R::ChannelRequestResolveAttachment(v) => ChannelRequest::ResolveAttachment {
            channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
            attachment_id: AttachmentId(read_id(v.attachment_id()?, budget)?),
        },
        R::ChannelRequestCatalogSnapshot(v) => ChannelRequest::CatalogSnapshot {
            after: v
                .after()?
                .map(|page| read_catalog_page(page, budget, depth))
                .transpose()?,
            limit: v.limit()?,
        },
        R::ChannelRequestCatalogSubscribe(v) => ChannelRequest::CatalogSubscribe {
            after: read_catalog_cursor(v.after()?, budget, depth)?,
            limit: v.limit()?,
            wait_ms: v.wait_ms()?,
        },
        R::ChannelRequestBeginFile(v) => {
            let channel_id = ChannelId(read_id(v.channel_id()?, budget)?);
            let key = read_id(v.key()?, budget)?;
            budget.node(depth)?;
            let spec = v.spec()?;
            ChannelRequest::BeginFile {
                channel_id,
                key,
                spec: AttachmentFileSpec {
                    display_name: read_text(spec.display_name()?, budget)?,
                    mime_type: read_text(spec.mime_type()?, budget)?,
                    byte_len: spec.byte_len()?,
                    download_only: spec.download_only()?,
                    alt_text: read_alt(spec.alt_text()?, budget)?,
                },
            }
        }
        R::ChannelRequestFileStatus(v) => ChannelRequest::FileStatus {
            channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
            key: read_id(v.key()?, budget)?,
        },
        R::ChannelRequestReadFile(v) => ChannelRequest::ReadFile {
            channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
            attachment_id: AttachmentId(read_id(v.attachment_id()?, budget)?),
        },
    };
    request.validate()?;
    Ok(request)
}

pub(super) fn write_response(
    b: &mut Builder,
    response: &ChannelResponse,
    budget: &mut Budget,
) -> Result<UnionOffset<g::ChannelResponse>> {
    use g::ChannelResponse as G;
    budget.node(0)?;
    Ok(match response {
        ChannelResponse::Listed {
            channels,
            next_after,
        } => {
            let channels = write_page(b, channels, budget, write_summary)?;
            let next_after = write_reply_id(b, next_after.as_ref(), budget)?;
            let offset = g::ChannelResponseListed::create(b, channels, next_after);
            G::create_channel_response_listed(b, offset)
        }
        ChannelResponse::ArchivedWorkspaces {
            workspace_ids,
            next_after,
        } => {
            let workspace_ids = write_id_page(b, workspace_ids, budget)?;
            let next_after = write_reply_id(b, next_after.as_ref(), budget)?;
            let offset = g::ChannelResponseArchivedWorkspaces::create(b, workspace_ids, next_after);
            G::create_channel_response_archived_workspaces(b, offset)
        }
        ChannelResponse::Members {
            participants,
            next_after,
        } => {
            let participants = write_page(b, participants, budget, write_participant)?;
            let next_after = write_reply_id(b, next_after.as_ref(), budget)?;
            let offset = g::ChannelResponseMembers::create(b, participants, next_after);
            G::create_channel_response_members(b, offset)
        }
        ChannelResponse::UserRoster {
            participants,
            next_after,
        } => {
            let participants = write_page(b, participants, budget, write_roster_entry)?;
            let next_after = write_reply_id(b, next_after.as_ref(), budget)?;
            let offset = g::ChannelResponseUserRoster::create(b, participants, next_after);
            G::create_channel_response_user_roster(b, offset)
        }
        ChannelResponse::ExplicitMembers {
            members,
            next_after,
        } => {
            let members = write_id_page(b, members, budget)?;
            let next_after = write_reply_id(b, next_after.as_ref(), budget)?;
            let offset = g::ChannelResponseExplicitMembers::create(b, members, next_after);
            G::create_channel_response_explicit_members(b, offset)
        }
        ChannelResponse::Channel { channel } => {
            let channel = write_summary(b, channel, budget, 1)?;
            let offset = g::ChannelResponseChannel::create(b, channel);
            G::create_channel_response_channel(b, offset)
        }
        ChannelResponse::Posted {
            channel_id,
            message,
            wake_count,
            attention,
            reply_ack,
        } => {
            let reply_ack = reply_ack
                .as_ref()
                .map(|ack| {
                    budget.node(1)?;
                    ensure!(
                        message.reply_to.as_ref() == Some(&ack.message_id),
                        "channel reply acknowledgment does not match the reply target"
                    );
                    valid_id(ack.message_id.as_ref())?;
                    let id = write_text(b, ack.message_id.as_ref(), budget)?;
                    Ok(g::ChannelReplyAck::create(b, id, ack.acknowledged))
                })
                .transpose()?;
            let message = write_message(b, message, None, budget, 1)?;
            let channel_id = write_reply_id(b, channel_id.as_ref(), budget)?;
            let offset = g::ChannelResponsePosted::create(
                b,
                message,
                *wake_count,
                *attention,
                channel_id,
                reply_ack,
            );
            G::create_channel_response_posted(b, offset)
        }
        ChannelResponse::History {
            messages,
            next_before,
            next_after,
            cursor,
            supports_attachment_spans,
        } => {
            let mut remaining = MAX_HISTORY_BYTES;
            let messages = write_page(b, messages, budget, |b, message, budget, depth| {
                charge_history(&mut remaining, message)?;
                write_renderable_message(b, message, budget, depth)
            })?;
            validate_history_continuations(*next_before, *next_after)?;
            let next_before = write_optional_sequence(b, *next_before, budget, 1)?;
            let next_after = write_optional_sequence(b, *next_after, budget, 1)?;
            let cursor = write_cursor(b, cursor, budget, 1)?;
            let offset = g::ChannelResponseHistory::create(
                b,
                messages,
                next_before,
                next_after,
                cursor,
                *supports_attachment_spans,
            );
            G::create_channel_response_history(b, offset)
        }
        ChannelResponse::Message { message } => {
            let message = write_renderable_message(b, message, budget, 1)?;
            let offset = g::ChannelResponseMessage::create(b, message);
            G::create_channel_response_message(b, offset)
        }
        ChannelResponse::ReadPosition { through } => {
            let offset = g::ChannelResponseReadPosition::create(b, *through);
            G::create_channel_response_read_position(b, offset)
        }
        ChannelResponse::Changes {
            cursor,
            changes,
            more,
            status,
        } => {
            let cursor = write_cursor(b, cursor, budget, 1)?;
            let changes = write_page(b, changes, budget, write_change)?;
            let status = match status {
                ChannelSubscriptionStatus::Active => g::ChannelSubscriptionStatus::Active,
                ChannelSubscriptionStatus::Closed => {
                    ensure!(!more, "a closed subscription cannot have more changes");
                    g::ChannelSubscriptionStatus::Closed
                }
            };
            let offset = g::ChannelResponseChanges::create(b, cursor, changes, *more, status);
            G::create_channel_response_changes(b, offset)
        }
        ChannelResponse::AttachmentThumbnail {
            attachment_id,
            bytes,
        } => {
            let id = write_text(b, attachment_id.as_ref(), budget)?;
            let bytes = bytes
                .as_ref()
                .map(|bytes| -> Result<_> {
                    valid_thumbnail_size(bytes.len())?;
                    budget.bytes(bytes.len())?;
                    Ok(b.create_vector(bytes.as_ref()))
                })
                .transpose()?;
            let offset = g::ChannelResponseAttachmentThumbnail::create(b, id, bytes);
            G::create_channel_response_attachment_thumbnail(b, offset)
        }
        ChannelResponse::QuestionResolved { receipt } => {
            let offset = questions::write_receipt(b, receipt, budget, 1)?;
            G::create_channel_response_question_resolved(b, offset)
        }
        ChannelResponse::AttachmentUploaded { attachment } => {
            valid_png_attachment(attachment.media_type)?;
            let attachment = write_descriptor(b, attachment, budget, 1)?;
            let offset = g::ChannelResponseAttachmentUploaded::create(b, attachment);
            G::create_channel_response_attachment_uploaded(b, offset)
        }
        ChannelResponse::Attachment { attachment, bytes } => {
            validate_png_attachment_bytes(attachment, bytes.len())?;
            let attachment = write_descriptor(b, attachment, budget, 1)?;
            budget.bytes(bytes.len())?;
            let bytes = b.create_vector(bytes.as_ref());
            let offset = g::ChannelResponseAttachment::create(b, attachment, bytes);
            G::create_channel_response_attachment(b, offset)
        }
        ChannelResponse::AttachmentResolved { attachment } => {
            attachment.require_resolved_file()?;
            let attachment = write_descriptor(b, attachment, budget, 1)?;
            let offset = g::ChannelResponseAttachmentResolved::create(b, attachment);
            G::create_channel_response_attachment_resolved(b, offset)
        }
        ChannelResponse::CatalogSnapshot {
            channels,
            cursor,
            next_after,
        } => {
            let channels = write_page(b, channels, budget, write_summary)?;
            let cursor = write_catalog_cursor(b, cursor, budget, 1)?;
            let next_after = next_after
                .as_ref()
                .map(|page| write_catalog_page(b, page, budget, 1))
                .transpose()?;
            let offset = g::ChannelResponseCatalogSnapshot::create(b, channels, cursor, next_after);
            G::create_channel_response_catalog_snapshot(b, offset)
        }
        ChannelResponse::CatalogChanges {
            cursor,
            changes,
            more,
        } => {
            let cursor = write_catalog_cursor(b, cursor, budget, 1)?;
            let changes = write_page(b, changes, budget, write_catalog_change)?;
            let offset = g::ChannelResponseCatalogChanges::create(b, cursor, changes, *more);
            G::create_channel_response_catalog_changes(b, offset)
        }
        ChannelResponse::CatalogReset {} => {
            budget.node(1)?;
            let offset = g::ChannelResponseCatalogReset::create(b);
            G::create_channel_response_catalog_reset(b, offset)
        }
    })
}

pub(super) fn read_response(
    value: g::ChannelResponseRef<'_>,
    budget: &mut Budget,
    owner: Option<&bytes::Bytes>,
) -> Result<ChannelResponse> {
    use g::ChannelResponseRef as R;
    budget.node(0)?;
    Ok(match value {
        R::ChannelResponseListed(v) => ChannelResponse::Listed {
            channels: read_vector(v.channels()?, MAX_PAGE_LIMIT.into(), budget, |v, b| {
                read_summary(v, b, 1)
            })?,
            next_after: read_optional_id(v.next_after()?, ChannelId, budget)?,
        },
        R::ChannelResponseArchivedWorkspaces(v) => ChannelResponse::ArchivedWorkspaces {
            workspace_ids: read_ids(
                v.workspace_ids()?,
                MAX_PAGE_LIMIT.into(),
                std::convert::identity,
                budget,
            )?,
            next_after: read_optional_id(v.next_after()?, std::convert::identity, budget)?,
        },
        R::ChannelResponseMembers(v) => ChannelResponse::Members {
            participants: read_vector(v.participants()?, MAX_PAGE_LIMIT.into(), budget, |v, b| {
                read_participant(v, b, 1)
            })?,
            next_after: read_optional_id(v.next_after()?, ParticipantId, budget)?,
        },
        R::ChannelResponseUserRoster(v) => ChannelResponse::UserRoster {
            participants: read_vector(v.participants()?, MAX_PAGE_LIMIT.into(), budget, |v, b| {
                read_roster_entry(v, b, 1)
            })?,
            next_after: read_optional_id(v.next_after()?, ParticipantId, budget)?,
        },
        R::ChannelResponseExplicitMembers(v) => ChannelResponse::ExplicitMembers {
            members: read_ids(v.members()?, MAX_PAGE_LIMIT.into(), ParticipantId, budget)?,
            next_after: read_optional_id(v.next_after()?, ParticipantId, budget)?,
        },
        R::ChannelResponseChannel(v) => ChannelResponse::Channel {
            channel: read_summary(v.channel()?, budget, 1)?,
        },
        R::ChannelResponsePosted(v) => {
            let message = read_message(v.message()?, None, budget, 1)?;
            let reply_ack = v
                .reply_ack()?
                .map(|ack| {
                    budget.node(1)?;
                    let message_id = MessageId(read_id(ack.message_id()?, budget)?);
                    ensure!(
                        message.reply_to.as_ref() == Some(&message_id),
                        "channel reply acknowledgment does not match the reply target"
                    );
                    Ok(ChannelReplyAck {
                        message_id,
                        acknowledged: ack.acknowledged()?,
                    })
                })
                .transpose()?;
            ChannelResponse::Posted {
                channel_id: read_optional_id(v.channel_id()?, ChannelId, budget)?,
                message,
                wake_count: v.wake_count()?,
                attention: v.attention()?,
                reply_ack,
            }
        }
        R::ChannelResponseHistory(v) => {
            let mut remaining = MAX_HISTORY_BYTES;
            let messages = read_vector(v.messages()?, MAX_PAGE_LIMIT.into(), budget, |v, b| {
                let message = read_renderable_message(v, b, 1)?;
                charge_history(&mut remaining, &message)?;
                Ok(message)
            })?;
            let next_before = read_optional_sequence(v.next_before()?, budget, 1)?;
            let next_after = read_optional_sequence(v.next_after()?, budget, 1)?;
            validate_history_continuations(next_before, next_after)?;
            ChannelResponse::History {
                messages,
                next_before,
                next_after,
                cursor: read_cursor(v.cursor()?, budget, 1)?,
                supports_attachment_spans: v.supports_attachment_spans()?,
            }
        }
        R::ChannelResponseMessage(v) => ChannelResponse::Message {
            message: Box::new(read_renderable_message(v.message()?, budget, 1)?),
        },
        R::ChannelResponseReadPosition(v) => ChannelResponse::ReadPosition {
            through: v.through()?,
        },
        R::ChannelResponseChanges(v) => {
            let more = v.more()?;
            let status = match v.status()? {
                g::ChannelSubscriptionStatus::Active => ChannelSubscriptionStatus::Active,
                g::ChannelSubscriptionStatus::Closed => {
                    ensure!(!more, "a closed subscription cannot have more changes");
                    ChannelSubscriptionStatus::Closed
                }
                g::ChannelSubscriptionStatus::Unspecified => {
                    anyhow::bail!("missing channel subscription status");
                }
            };
            ChannelResponse::Changes {
                cursor: read_cursor(v.cursor()?, budget, 1)?,
                changes: read_vector(v.changes()?, MAX_PAGE_LIMIT.into(), budget, |v, b| {
                    read_change(v, b, 1)
                })?,
                more,
                status,
            }
        }
        R::ChannelResponseQuestionResolved(v) => ChannelResponse::QuestionResolved {
            receipt: questions::read_receipt(v, budget, 1)?,
        },
        R::ChannelResponseAttachmentUploaded(v) => {
            let attachment = read_descriptor(v.attachment()?, budget, 1)?;
            valid_png_attachment(attachment.media_type)?;
            ChannelResponse::AttachmentUploaded { attachment }
        }
        R::ChannelResponseAttachment(v) => {
            let attachment = read_descriptor(v.attachment()?, budget, 1)?;
            let bytes = v.bytes()?;
            validate_png_attachment_bytes(&attachment, bytes.len())?;
            ChannelResponse::Attachment {
                attachment,
                bytes: retain_binary(bytes, owner, budget)?,
            }
        }
        R::ChannelResponseAttachmentResolved(v) => {
            let attachment = read_descriptor(v.attachment()?, budget, 1)?;
            attachment.require_resolved_file()?;
            ChannelResponse::AttachmentResolved { attachment }
        }
        R::ChannelResponseAttachmentThumbnail(v) => {
            let attachment_id = AttachmentId(read_id(v.attachment_id()?, budget)?);
            let bytes = v
                .bytes()?
                .map(|bytes| {
                    valid_thumbnail_size(bytes.len())?;
                    retain_binary(bytes, owner, budget)
                })
                .transpose()?;
            ChannelResponse::AttachmentThumbnail {
                attachment_id,
                bytes,
            }
        }
        R::ChannelResponseCatalogSnapshot(v) => ChannelResponse::CatalogSnapshot {
            channels: read_vector(v.channels()?, MAX_PAGE_LIMIT.into(), budget, |v, b| {
                read_summary(v, b, 1)
            })?,
            cursor: read_catalog_cursor(v.cursor()?, budget, 1)?,
            next_after: v
                .next_after()?
                .map(|page| read_catalog_page(page, budget, 1))
                .transpose()?,
        },
        R::ChannelResponseCatalogChanges(v) => ChannelResponse::CatalogChanges {
            cursor: read_catalog_cursor(v.cursor()?, budget, 1)?,
            changes: read_vector(
                v.changes()?,
                MAX_PAGE_LIMIT.into(),
                budget,
                read_catalog_change,
            )?,
            more: v.more()?,
        },
        R::ChannelResponseCatalogReset(_) => {
            budget.node(1)?;
            ChannelResponse::CatalogReset {}
        }
    })
}

pub(super) fn write_post(
    b: &mut Builder,
    value: &ChannelPost,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::ChannelPost>> {
    budget.node(depth)?;
    let key = write_text(b, &value.idempotency_key, budget)?;
    let text = write_text(b, &value.text, budget)?;
    let mentions = write_ids(b, &value.mentions, budget)?;
    let reply_to = write_optional_id(b, value.reply_to.as_ref(), budget)?;
    let attachments = write_ids(b, &value.attachments, budget)?;
    let source = write_source(b, value.source.as_deref(), budget, depth + 1)?;
    let mention_spans = (!value.mention_spans.is_empty())
        .then(|| {
            write_vector(b, &value.mention_spans, budget, |b, span, budget| {
                budget.node(depth + 1)?;
                let participant_id = write_text(b, span.participant_id.as_ref(), budget)?;
                Ok(g::ChannelMentionSpan::create(
                    b,
                    span.start,
                    span.end,
                    participant_id,
                ))
            })
        })
        .transpose()?;
    let attachment_spans = write_attachment_spans(b, &value.attachment_spans, budget, depth)?;
    let questions = (!value.questions.is_empty())
        .then(|| questions::write_questions(b, &value.questions, budget, depth + 1))
        .transpose()?;
    Ok(g::ChannelPost::create(
        b,
        key,
        text,
        g::PostIntent::from(value.intent),
        mentions,
        reply_to,
        attachments,
        mention_spans,
        source,
        value.acknowledge_reply,
        attachment_spans,
        questions,
    ))
}

pub(super) fn read_post(
    v: g::ChannelPostRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<ChannelPost> {
    budget.node(depth)?;
    Ok(ChannelPost {
        idempotency_key: read_id(v.idempotency_key()?, budget)?,
        text: read_body(v.text()?, budget)?,
        intent: v.intent()?.into(),
        mentions: read_ids(v.mentions()?, MAX_MENTIONS, ParticipantId, budget)?,
        reply_to: read_optional_id(v.reply_to()?, MessageId, budget)?,
        attachments: read_ids(v.attachments()?, MAX_ATTACHMENTS, AttachmentId, budget)?,
        source: read_source(v.source()?, budget, depth + 1)?,
        acknowledge_reply: v.acknowledge_reply()?,
        questions: v
            .questions()?
            .map(|values| questions::read_questions(values, budget, depth + 1))
            .transpose()?
            .unwrap_or_default(),
        attachment_spans: read_attachment_spans(v.attachment_spans()?, budget, depth)?,
        mention_spans: v
            .mention_spans()?
            .map(|spans| {
                read_vector(spans, MAX_MENTIONS, budget, |span, budget| {
                    budget.node(depth + 1)?;
                    Ok(ChannelMentionSpan {
                        start: span.start()?,
                        end: span.end()?,
                        participant_id: ParticipantId(read_id(span.participant_id()?, budget)?),
                    })
                })
            })
            .transpose()?
            .unwrap_or_default(),
    })
}

fn write_attachment_spans(
    b: &mut Builder,
    spans: &[ChannelAttachmentSpan],
    budget: &mut Budget,
    depth: usize,
) -> Result<Option<Offset<[Offset<g::ChannelAttachmentSpan>]>>> {
    (!spans.is_empty())
        .then(|| {
            write_vector(b, spans, budget, |b, span, budget| {
                budget.node(depth + 1)?;
                let id = write_text(b, span.attachment_id.as_ref(), budget)?;
                Ok(g::ChannelAttachmentSpan::create(
                    b, span.start, span.end, id,
                ))
            })
        })
        .transpose()
}

fn read_attachment_spans<'a>(
    spans: Option<Vector<'a, planus::Result<g::ChannelAttachmentSpanRef<'a>>>>,
    budget: &mut Budget,
    depth: usize,
) -> Result<Vec<ChannelAttachmentSpan>> {
    Ok(spans
        .map(|spans| {
            read_vector(spans, MAX_ATTACHMENTS, budget, |span, budget| {
                budget.node(depth + 1)?;
                Ok(ChannelAttachmentSpan {
                    start: span.start()?,
                    end: span.end()?,
                    attachment_id: AttachmentId(read_id(span.attachment_id()?, budget)?),
                })
            })
        })
        .transpose()?
        .unwrap_or_default())
}

fn write_source(
    b: &mut Builder,
    value: Option<&ChannelSource>,
    budget: &mut Budget,
    depth: usize,
) -> Result<Option<Offset<g::ChannelSource>>> {
    let Some(value) = value else {
        return Ok(None);
    };
    budget.node(depth)?;
    let channel_id = write_text(b, value.channel_id.as_ref(), budget)?;
    let message_id = write_text(b, value.message_id.as_ref(), budget)?;
    Ok(Some(g::ChannelSource::create(b, channel_id, message_id)))
}

fn read_source(
    value: Option<g::ChannelSourceRef<'_>>,
    budget: &mut Budget,
    depth: usize,
) -> Result<Option<Box<ChannelSource>>> {
    let Some(value) = value else {
        return Ok(None);
    };
    budget.node(depth)?;
    let channel_id = value.channel_id()?;
    let message_id = value.message_id()?;
    valid_source_ids(channel_id, message_id)?;
    Ok(Some(Box::new(ChannelSource {
        channel_id: ChannelId(read_text(channel_id, budget)?),
        message_id: MessageId(read_text(message_id, budget)?),
    })))
}

fn write_summary(
    b: &mut Builder,
    value: &ChannelSummary,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::ChannelSummary>> {
    budget.node(depth)?;
    valid_id(value.id.as_ref())?;
    valid_id(&value.workspace_id)?;
    valid_name(&value.name)?;
    validate_summary_position(
        value.last_sequence,
        value.read_through,
        value.unread_attention,
        value.unread_attention_count,
    )?;
    let id = write_text(b, value.id.as_ref(), budget)?;
    let workspace = write_text(b, &value.workspace_id, budget)?;
    let name = write_text(b, &value.name, budget)?;
    let settings = write_settings(b, value.settings, budget, depth + 1)?;
    let role_thread = value
        .role_thread
        .map(|thread| -> Result<_> {
            budget.node(depth + 1)?;
            Ok(g::RoleThread::create(
                b,
                super::roles::write_role(thread.role),
                thread.archived,
            ))
        })
        .transpose()?;
    let open_questions = value
        .open_questions
        .as_ref()
        .map(|open| questions::write_open(b, open, value.last_sequence, budget, depth + 1))
        .transpose()?;
    Ok(g::ChannelSummary::create(
        b,
        id,
        workspace,
        name,
        g::MembershipMode::from(value.membership),
        settings,
        value.last_sequence,
        value.read_through,
        value.unread_attention,
        value.direct,
        role_thread,
        value.unread_attention_count,
        open_questions,
        value.question_change,
    ))
}

fn validate_summary_position(
    last_sequence: u64,
    read_through: u64,
    unread_attention: bool,
    unread_attention_count: u32,
) -> Result<()> {
    ensure!(
        read_through <= last_sequence,
        "invalid channel read position"
    );
    ensure!(
        u64::from(unread_attention_count) <= last_sequence - read_through,
        "invalid unread attention count"
    );
    ensure!(
        unread_attention_count == 0 || unread_attention,
        "unread attention count requires unread attention"
    );
    Ok(())
}

fn read_summary(
    v: g::ChannelSummaryRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<ChannelSummary> {
    budget.node(depth)?;
    let last_sequence = v.last_sequence()?;
    let read_through = v.read_through()?;
    let unread_attention = v.unread_attention()?;
    let unread_attention_count = v.unread_attention_count()?;
    validate_summary_position(
        last_sequence,
        read_through,
        unread_attention,
        unread_attention_count,
    )?;
    Ok(ChannelSummary {
        id: ChannelId(read_id(v.id()?, budget)?),
        workspace_id: read_id(v.workspace_id()?, budget)?,
        name: read_name(v.name()?, budget)?,
        membership: v.membership()?.into(),
        settings: read_settings(v.settings()?, budget, depth + 1)?,
        last_sequence,
        read_through,
        unread_attention,
        direct: v.direct()?,
        role_thread: v
            .role_thread()?
            .map(|thread| -> Result<_> {
                budget.node(depth + 1)?;
                Ok(crate::roles::RoleThread {
                    role: super::roles::read_role(thread.role()?),
                    archived: thread.archived()?,
                })
            })
            .transpose()?,
        unread_attention_count,
        open_questions: v
            .open_questions()?
            .map(|open| questions::read_open(open, last_sequence, budget, depth + 1))
            .transpose()?,
        question_change: v.question_change()?,
    })
}

fn write_message(
    b: &mut Builder,
    value: &MessageSummary,
    text: Option<&str>,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::ChannelMessageSummary>> {
    budget.node(depth)?;
    valid_id(value.id.as_ref())?;
    ensure!(value.sequence > 0, "zero channel post sequence");
    valid_references(&value.mentions, value.reply_to.as_ref(), &value.attachments)?;
    if let Some(source) = &value.source {
        valid_source_ids(source.channel_id.as_ref(), source.message_id.as_ref())?;
    }
    value.validate_mention_spans(text)?;
    validate_coordinator_addressee(value)?;
    let id = write_text(b, value.id.as_ref(), budget)?;
    let author = write_participant(b, &value.author, budget, depth + 1)?;
    let mentions = write_ids(b, &value.mentions, budget)?;
    let reply = write_optional_id(b, value.reply_to.as_ref(), budget)?;
    let attachments = write_ids(b, &value.attachments, budget)?;
    let source = write_source(b, value.source.as_deref(), budget, depth + 1)?;
    let mention_spans = (!value.mention_spans.is_empty())
        .then(|| {
            write_vector(b, &value.mention_spans, budget, |b, span, budget| {
                budget.node(depth + 1)?;
                let participant = write_participant(b, &span.participant, budget, depth + 2)?;
                Ok(g::ChannelResolvedMentionSpan::create(
                    b,
                    span.start,
                    span.end,
                    participant,
                ))
            })
        })
        .transpose()?;
    let role = write_attribution(b, value.role.as_ref(), budget, depth + 1)?;
    ensure!(
        role.is_none() || value.author.kind == ParticipantKind::Agent,
        "user posts cannot carry role attribution"
    );
    let coordinator_addressee = value
        .coordinator_addressee
        .as_ref()
        .map(|holder| write_participant(b, holder, budget, depth + 1))
        .transpose()?;
    validate_event(value)?;
    let event = value
        .event
        .as_ref()
        .map(|event| -> Result<_> {
            budget.node(depth + 1)?;
            let kind = write_text(b, &event.kind, budget)?;
            let id = write_text(b, &event.id, budget)?;
            let url = write_optional_text(b, event.url.as_deref(), budget)?;
            Ok(g::ChannelEvent::create(b, kind, id, url))
        })
        .transpose()?;
    Ok(g::ChannelMessageSummary::create(
        b,
        id,
        value.sequence,
        author,
        value.posted_at_ms,
        g::PostIntent::from(value.intent),
        mentions,
        reply,
        attachments,
        mention_spans,
        source,
        role,
        coordinator_addressee,
        event,
    ))
}

fn read_message(
    v: g::ChannelMessageSummaryRef<'_>,
    text: Option<&str>,
    budget: &mut Budget,
    depth: usize,
) -> Result<MessageSummary> {
    budget.node(depth)?;
    let sequence = v.sequence()?;
    ensure!(sequence > 0, "zero channel post sequence");
    let mentions = read_ids(v.mentions()?, MAX_MENTIONS, ParticipantId, budget)?;
    let reply_to = read_optional_id(v.reply_to()?, MessageId, budget)?;
    let attachments = read_ids(v.attachments()?, MAX_ATTACHMENTS, AttachmentId, budget)?;
    valid_references(&mentions, reply_to.as_ref(), &attachments)?;
    let message = MessageSummary {
        id: MessageId(read_id(v.id()?, budget)?),
        sequence,
        author: read_participant(v.author()?, budget, depth + 1)?,
        posted_at_ms: v.posted_at_ms()?,
        intent: v.intent()?.into(),
        mentions,
        reply_to,
        attachments,
        mention_spans: v
            .mention_spans()?
            .map(|spans| {
                read_vector(spans, MAX_MENTIONS, budget, |span, budget| {
                    budget.node(depth + 1)?;
                    Ok(ChannelResolvedMentionSpan {
                        start: span.start()?,
                        end: span.end()?,
                        participant: read_participant(span.participant()?, budget, depth + 2)?,
                    })
                })
            })
            .transpose()?
            .unwrap_or_default(),
        source: read_source(v.source()?, budget, depth + 1)?,
        role: read_attribution(v.role()?, budget, depth + 1)?,
        coordinator_addressee: v
            .coordinator_addressee()?
            .map(|holder| read_participant(holder, budget, depth + 1))
            .transpose()?,
        event: v
            .event()?
            .map(|event| -> Result<_> {
                budget.node(depth + 1)?;
                Ok(Box::new(ChannelEvent {
                    kind: read_id(event.kind()?, budget)?,
                    id: read_id(event.id()?, budget)?,
                    url: event.url()?.map(|url| read_text(url, budget)).transpose()?,
                }))
            })
            .transpose()?,
    };
    ensure!(
        message.role.is_none() || message.author.kind == ParticipantKind::Agent,
        "user posts cannot carry role attribution"
    );
    message.validate_mention_spans(text)?;
    validate_coordinator_addressee(&message)?;
    validate_event(&message)?;
    Ok(message)
}

fn validate_event(message: &MessageSummary) -> Result<()> {
    ensure!(
        (message.author.kind == ParticipantKind::System) == message.event.is_some(),
        "a channel event identity requires the backend author, and only it"
    );
    message
        .event
        .as_ref()
        .map_or(Ok(()), |event| event.validate())
}

fn validate_coordinator_addressee(message: &MessageSummary) -> Result<()> {
    ensure!(
        message.coordinator_addressee.as_ref().is_none_or(|holder| {
            holder.kind == ParticipantKind::Agent
                && holder.id != message.author.id
                && message.mentions.contains(&holder.id)
        }),
        "coordinator addressee must be an addressed agent other than the author"
    );
    Ok(())
}

fn write_renderable_message(
    b: &mut Builder,
    value: &ChannelMessage,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::ChannelMessage>> {
    budget.node(depth)?;
    value.validate_attachments()?;
    value.validate_questions()?;
    validate_retained_body(&value.text)?;
    let message = write_message(b, &value.message, Some(&value.text), budget, depth + 1)?;
    let text = write_text(b, &value.text, budget)?;
    let attachments = write_vector(b, &value.attachments, budget, |b, value, budget| {
        write_descriptor(b, value, budget, depth + 1)
    })?;
    validate_renderable_attribution(value)?;
    let delegation = value
        .current_delegation
        .as_ref()
        .map(|id| write_text(b, &id.0, budget))
        .transpose()?;
    let spans = write_attachment_spans(b, &value.attachment_spans, budget, depth)?;
    let model = write_model(b, value.author_model.as_deref(), budget, depth + 1)?;
    let form = value
        .question_form
        .as_deref()
        .map(|form| questions::write_form(b, form, budget, depth + 1))
        .transpose()?;
    let answer = value
        .question_answer
        .as_deref()
        .map(|answer| questions::write_answered(b, answer, budget, depth + 1))
        .transpose()?;
    Ok(g::ChannelMessage::create(
        b,
        message,
        text,
        attachments,
        delegation,
        spans,
        value.author_harness.map(write_harness_kind),
        model,
        form,
        answer,
    ))
}

fn read_renderable_message(
    v: g::ChannelMessageRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<ChannelMessage> {
    budget.node(depth)?;
    let text = v.text()?;
    validate_retained_body(text)?;
    let message = ChannelMessage {
        message: read_message(v.message()?, Some(text), budget, depth + 1)?,
        text: read_text(text, budget)?,
        attachments: read_vector(v.attachments()?, MAX_ATTACHMENTS, budget, |v, b| {
            read_descriptor(v, b, depth + 1)
        })?,
        attachment_spans: read_attachment_spans(v.attachment_spans()?, budget, depth)?,
        current_delegation: v
            .current_delegation()?
            .map(|id| read_id(id, budget).map(crate::roles::RoleGrantId))
            .transpose()?,
        author_harness: v.author_harness()?.map(read_harness_kind),
        author_model: read_model(v.author_model()?, budget, depth + 1)?.map(Into::into),
        question_form: v
            .question_form()?
            .map(|form| questions::read_form(form, budget, depth + 1).map(Box::new))
            .transpose()?,
        question_answer: v
            .question_answer()?
            .map(|answer| questions::read_answered(answer, budget, depth + 1).map(Box::new))
            .transpose()?,
    };
    message.validate_attachments()?;
    message.validate_questions()?;
    validate_renderable_attribution(&message)?;
    Ok(message)
}

fn validate_renderable_attribution(value: &ChannelMessage) -> Result<()> {
    ensure!(
        value.author_harness.is_none() || value.message.author.kind == ParticipantKind::Agent,
        "only agent posts can carry harness attribution"
    );
    ensure!(
        value.author_model.is_none() || value.author_harness.is_some(),
        "model attribution requires an authenticated harness"
    );
    ensure!(
        value.current_delegation.as_ref().is_none_or(|id| {
            value
                .message
                .role
                .as_ref()
                .is_some_and(|role| &role.grant_id == id)
        }),
        "current delegation must match historical tenure"
    );
    Ok(())
}

fn write_attribution(
    b: &mut Builder,
    role: Option<&crate::roles::RoleAttribution>,
    budget: &mut Budget,
    depth: usize,
) -> Result<Option<Offset<g::RoleAttribution>>> {
    role.map(|role| {
        budget.node(depth)?;
        valid_id(&role.grant_id.0)?;
        let id = write_text(b, &role.grant_id.0, budget)?;
        Ok(g::RoleAttribution::create(
            b,
            super::roles::write_role(role.role),
            id,
        ))
    })
    .transpose()
}

fn read_attribution(
    role: Option<g::RoleAttributionRef<'_>>,
    budget: &mut Budget,
    depth: usize,
) -> Result<Option<crate::roles::RoleAttribution>> {
    role.map(|role| {
        budget.node(depth)?;
        Ok(crate::roles::RoleAttribution {
            role: super::roles::read_role(role.role()?),
            grant_id: crate::roles::RoleGrantId(read_id(role.grant_id()?, budget)?),
        })
    })
    .transpose()
}

fn validate_retained_body(text: &str) -> Result<()> {
    // Direct send_message preserves the original UTF-8 and has a larger bound
    // than the shared composer, whose separate request limits are unchanged.
    ensure!(
        text.len() <= MAX_DIRECT_MESSAGE_BYTES,
        "retained channel message exceeds byte limit"
    );
    Ok(())
}

fn charge_history(remaining: &mut usize, message: &ChannelMessage) -> Result<()> {
    *remaining = remaining
        .checked_sub(message.content_bytes())
        .ok_or_else(|| anyhow::anyhow!("channel history page exceeds byte limit"))?;
    Ok(())
}

fn validate_history_continuations(before: Option<u64>, after: Option<u64>) -> Result<()> {
    ensure!(
        before != Some(0) && after != Some(0),
        "channel history continuation cannot be zero"
    );
    Ok(())
}

pub(super) fn write_participant(
    b: &mut Builder,
    value: &Participant,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::ChannelParticipant>> {
    budget.node(depth)?;
    value.validate()?;
    let id = write_text(b, value.id.as_ref(), budget)?;
    let name = write_text(b, &value.display_name, budget)?;
    Ok(g::ChannelParticipant::create(
        b,
        id,
        g::ParticipantKind::from(value.kind),
        name,
    ))
}

pub(super) fn read_participant(
    v: g::ChannelParticipantRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<Participant> {
    budget.node(depth)?;
    Ok(Participant {
        id: ParticipantId(read_id(v.id()?, budget)?),
        kind: v.kind()?.into(),
        display_name: read_name(v.display_name()?, budget)?,
    })
}

pub(super) fn write_mention_binding(
    b: &mut Builder,
    value: &ChannelMentionBinding,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::ChannelMentionBinding>> {
    budget.node(depth)?;
    let participant_id = write_text(b, value.participant_id.as_ref(), budget)?;
    let launch_id = write_text(b, &value.launch_id, budget)?;
    Ok(g::ChannelMentionBinding::create(
        b,
        participant_id,
        launch_id,
        value.binding_generation,
    ))
}

pub(super) fn read_mention_binding(
    value: g::ChannelMentionBindingRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<ChannelMentionBinding> {
    budget.node(depth)?;
    let binding_generation = value.binding_generation()?;
    ensure!(
        binding_generation != 0,
        "missing channel mention binding generation"
    );
    Ok(ChannelMentionBinding {
        participant_id: ParticipantId(read_id(value.participant_id()?, budget)?),
        launch_id: read_id(value.launch_id()?, budget)?,
        binding_generation,
    })
}

fn write_roster_entry(
    b: &mut Builder,
    entry: &ChannelRosterEntry,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::ChannelRosterEntry>> {
    budget.node(depth)?;
    entry.validate_binding_relationship()?;
    let participant = write_participant(b, &entry.participant, budget, depth + 1)?;
    let binding = entry
        .binding
        .as_ref()
        .map(|value| {
            value.validate()?;
            write_mention_binding(b, value, budget, depth + 1)
        })
        .transpose()?;
    let role = write_attribution(b, entry.role.as_ref(), budget, depth + 1)?;
    let model = write_model(b, entry.model.as_deref(), budget, depth + 1)?;
    Ok(g::ChannelRosterEntry::create(
        b,
        participant,
        binding,
        role,
        model,
    ))
}

fn read_roster_entry(
    value: g::ChannelRosterEntryRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<ChannelRosterEntry> {
    budget.node(depth)?;
    let entry = ChannelRosterEntry {
        participant: read_participant(value.participant()?, budget, depth + 1)?,
        binding: value
            .binding()?
            .map(|value| read_mention_binding(value, budget, depth + 1))
            .transpose()?,
        role: read_attribution(value.role()?, budget, depth + 1)?,
        model: read_model(value.model()?, budget, depth + 1)?.map(Into::into),
    };
    entry.validate_binding_relationship()?;
    Ok(entry)
}

fn write_settings(
    b: &mut Builder,
    value: ChannelSettings,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::ChannelSettings>> {
    budget.node(depth)?;
    Ok(g::ChannelSettings::create(
        b,
        g::WakePolicy::from(value.user_wake),
        g::WakePolicy::from(value.agent_wake),
        value.attention_questions,
        value.attention_reports,
        value.attention_notes,
        value.agent_wake_coordinator,
    ))
}

fn read_settings(
    v: g::ChannelSettingsRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<ChannelSettings> {
    budget.node(depth)?;
    Ok(ChannelSettings {
        user_wake: v.user_wake()?.into(),
        agent_wake: v.agent_wake()?.into(),
        attention_questions: v.attention_questions()?,
        attention_reports: v.attention_reports()?,
        attention_notes: v.attention_notes()?,
        agent_wake_coordinator: v.agent_wake_coordinator()?,
    })
}

fn write_cursor(
    b: &mut Builder,
    value: &ChannelCursor,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::ChannelCursor>> {
    budget.node(depth)?;
    valid_id(value.channel_id.as_ref())?;
    let channel = write_text(b, value.channel_id.as_ref(), budget)?;
    Ok(g::ChannelCursor::create(b, channel, value.sequence))
}

fn read_cursor(
    v: g::ChannelCursorRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<ChannelCursor> {
    budget.node(depth)?;
    Ok(ChannelCursor {
        channel_id: ChannelId(read_id(v.channel_id()?, budget)?),
        sequence: v.sequence()?,
    })
}

fn write_catalog_cursor(
    b: &mut Builder,
    cursor: &ChannelCatalogCursor,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::ChannelCatalogCursor>> {
    budget.node(depth)?;
    valid_id(&cursor.store_id)?;
    let store = write_text(b, &cursor.store_id, budget)?;
    Ok(g::ChannelCatalogCursor::create(b, store, cursor.sequence))
}

fn read_catalog_cursor(
    cursor: g::ChannelCatalogCursorRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<ChannelCatalogCursor> {
    budget.node(depth)?;
    Ok(ChannelCatalogCursor {
        store_id: read_id(cursor.store_id()?, budget)?,
        sequence: cursor.sequence()?,
    })
}

fn write_catalog_page(
    b: &mut Builder,
    page: &ChannelCatalogPage,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::ChannelCatalogPage>> {
    budget.node(depth)?;
    valid_id(&page.workspace_id)?;
    valid_id(page.channel_id.as_ref())?;
    let cursor = write_catalog_cursor(b, &page.cursor, budget, depth + 1)?;
    let workspace = write_text(b, &page.workspace_id, budget)?;
    let channel = write_text(b, page.channel_id.as_ref(), budget)?;
    Ok(g::ChannelCatalogPage::create(b, cursor, workspace, channel))
}

fn read_catalog_page(
    page: g::ChannelCatalogPageRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<ChannelCatalogPage> {
    budget.node(depth)?;
    Ok(ChannelCatalogPage {
        cursor: read_catalog_cursor(page.cursor()?, budget, depth + 1)?,
        workspace_id: read_id(page.workspace_id()?, budget)?,
        channel_id: ChannelId(read_id(page.channel_id()?, budget)?),
    })
}

fn write_catalog_change(
    b: &mut Builder,
    change: &ChannelCatalogChange,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::ChannelCatalogChange>> {
    use g::ChannelCatalogChangeBody as Body;
    budget.node(depth)?;
    budget.node(depth + 1)?;
    let body = match change {
        ChannelCatalogChange::Upsert { channel } => {
            let channel = write_summary(b, channel, budget, depth + 2)?;
            let offset = g::ChannelCatalogUpsert::create(b, channel);
            Body::create_channel_catalog_upsert(b, offset)
        }
        ChannelCatalogChange::WorkspaceClosed { workspace_id } => {
            valid_id(workspace_id)?;
            let workspace = write_text(b, workspace_id, budget)?;
            let offset = g::ChannelCatalogWorkspaceClosed::create(b, workspace);
            Body::create_channel_catalog_workspace_closed(b, offset)
        }
    };
    Ok(g::ChannelCatalogChange::create(b, body))
}

fn read_catalog_change(
    change: g::ChannelCatalogChangeRef<'_>,
    budget: &mut Budget,
) -> Result<ChannelCatalogChange> {
    use g::ChannelCatalogChangeBodyRef as Body;
    budget.node(1)?;
    budget.node(2)?;
    Ok(match change.body()? {
        Body::ChannelCatalogUpsert(v) => ChannelCatalogChange::Upsert {
            channel: read_summary(v.channel()?, budget, 3)?,
        },
        Body::ChannelCatalogWorkspaceClosed(v) => ChannelCatalogChange::WorkspaceClosed {
            workspace_id: read_id(v.workspace_id()?, budget)?,
        },
    })
}

fn write_change(
    b: &mut Builder,
    value: &ChannelChange,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::ChannelChange>> {
    budget.node(depth)?;
    value.validate()?;
    let message = write_optional_id(b, value.message_id.as_ref(), budget)?;
    Ok(g::ChannelChange::create(
        b,
        value.sequence,
        g::ChannelChangeKind::from(value.kind),
        message,
    ))
}

fn read_change(
    v: g::ChannelChangeRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<ChannelChange> {
    budget.node(depth)?;
    let change = ChannelChange {
        sequence: v.sequence()?,
        kind: v.kind()?.into(),
        message_id: read_optional_id(v.message_id()?, MessageId, budget)?,
    };
    change.validate()?;
    Ok(change)
}

fn write_descriptor(
    b: &mut Builder,
    value: &AttachmentDescriptor,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::AttachmentDescriptor>> {
    budget.node(depth)?;
    value.validate()?;
    let id = write_text(b, value.id.as_ref(), budget)?;
    let alt = write_optional_text(b, value.alt_text.as_deref(), budget)?;
    let file = value
        .file
        .as_ref()
        .map(|file| write_attachment_file(b, file, budget, depth + 1))
        .transpose()?;
    Ok(g::AttachmentDescriptor::create(
        b,
        id,
        g::AttachmentMediaType::from(value.media_type),
        alt,
        value.byte_len,
        file,
    ))
}

fn read_descriptor(
    v: g::AttachmentDescriptorRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<AttachmentDescriptor> {
    budget.node(depth)?;
    let byte_len = v.byte_len()?;
    let media_type = v.media_type()?.into();
    let file = v.file()?;
    valid_attachment_descriptor_size(media_type, file.is_some(), byte_len)?;
    Ok(AttachmentDescriptor {
        id: AttachmentId(read_id(v.id()?, budget)?),
        media_type,
        alt_text: read_alt(v.alt_text()?, budget)?,
        byte_len,
        file: file
            .map(|file| read_attachment_file(file, budget, depth + 1))
            .transpose()?,
    })
}

fn write_attachment_file(
    b: &mut Builder,
    file: &AttachmentFile,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::AttachmentFile>> {
    budget.node(depth)?;
    let session_id = write_text(b, &file.session_id, budget)?;
    let host_path = path_bytes(&file.host_path)?;
    budget.bytes(host_path.len())?;
    let host_path = b.create_vector(host_path.as_ref());
    let display_name = write_text(b, &file.display_name, budget)?;
    let mime_type = write_text(b, &file.mime_type, budget)?;
    let sha256 = write_text(b, &file.sha256, budget)?;
    Ok(g::AttachmentFile::create(
        b,
        session_id,
        host_path,
        display_name,
        mime_type,
        sha256,
        file.download_only,
    ))
}

fn read_attachment_file(
    file: g::AttachmentFileRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<AttachmentFile> {
    budget.node(depth)?;
    let host_path_bytes = file.host_path()?;
    let host_path = path_ref(host_path_bytes)?;
    valid_file_host_path(host_path)?;
    let display_name = file.display_name()?;
    let mime_type = file.mime_type()?;
    valid_file_metadata(display_name, mime_type)?;
    let sha256 = file.sha256()?;
    valid_file_sha256(sha256)?;
    budget.bytes(host_path_bytes.len())?;
    Ok(AttachmentFile {
        session_id: read_id(file.session_id()?, budget)?,
        host_path: host_path.to_owned(),
        display_name: read_text(display_name, budget)?,
        mime_type: read_text(mime_type, budget)?,
        sha256: read_text(sha256, budget)?,
        download_only: file.download_only()?,
    })
}

fn write_optional_sequence(
    b: &mut Builder,
    value: Option<u64>,
    budget: &mut Budget,
    depth: usize,
) -> Result<Option<Offset<g::OptionalU64>>> {
    value
        .map(|value| {
            budget.node(depth)?;
            Ok(g::OptionalU64::create(b, value))
        })
        .transpose()
}

fn read_optional_sequence(
    value: Option<g::OptionalU64Ref<'_>>,
    budget: &mut Budget,
    depth: usize,
) -> Result<Option<u64>> {
    value
        .map(|value| {
            budget.node(depth)?;
            Ok(value.value()?)
        })
        .transpose()
}

fn read_id(value: &str, budget: &mut Budget) -> Result<String> {
    valid_id(value)?;
    read_text(value, budget)
}

fn read_name(value: &str, budget: &mut Budget) -> Result<String> {
    valid_name(value)?;
    read_text(value, budget)
}

fn read_body(value: &str, budget: &mut Budget) -> Result<String> {
    valid_post_text(value)?;
    read_text(value, budget)
}

fn read_alt(value: Option<&str>, budget: &mut Budget) -> Result<Option<String>> {
    valid_alt_text(value)?;
    value.map(|v| read_text(v, budget)).transpose()
}

fn write_optional_id(
    b: &mut Builder,
    value: Option<&impl AsRef<str>>,
    budget: &mut Budget,
) -> Result<Option<Offset<str>>> {
    write_optional_text(b, value.map(AsRef::as_ref), budget)
}

fn write_reply_id(
    b: &mut Builder,
    value: Option<&impl AsRef<str>>,
    budget: &mut Budget,
) -> Result<Option<Offset<str>>> {
    if let Some(value) = value {
        valid_id(value.as_ref())?;
    }
    write_optional_id(b, value, budget)
}

fn read_optional_id<T>(
    value: Option<&str>,
    id: impl Fn(String) -> T,
    budget: &mut Budget,
) -> Result<Option<T>> {
    value
        .map(|value| read_id(value, budget).map(id))
        .transpose()
}

fn write_ids(
    b: &mut Builder,
    values: &[impl AsRef<str>],
    budget: &mut Budget,
) -> Result<Offset<[Offset<str>]>> {
    write_vector(b, values, budget, |b, value, budget| {
        write_text(b, value.as_ref(), budget)
    })
}

fn write_id_page(
    b: &mut Builder,
    values: &[impl AsRef<str>],
    budget: &mut Budget,
) -> Result<Offset<[Offset<str>]>> {
    write_page(b, values, budget, |b, value, budget, _| {
        valid_id(value.as_ref())?;
        write_text(b, value.as_ref(), budget)
    })
}

fn read_ids<'a, T>(
    values: Vector<'a, planus::Result<&'a str>>,
    max: usize,
    id: impl Fn(String) -> T,
    budget: &mut Budget,
) -> Result<Vec<T>> {
    read_vector(values, max, budget, |value, budget| {
        read_id(value, budget).map(&id)
    })
}

fn write_page<T, G: ?Sized>(
    b: &mut Builder,
    values: &[T],
    budget: &mut Budget,
    mut write: impl FnMut(&mut Builder, &T, &mut Budget, usize) -> Result<Offset<G>>,
) -> Result<Offset<[Offset<G>]>> {
    ensure!(
        values.len() <= usize::from(MAX_PAGE_LIMIT),
        "channel page exceeds limit"
    );
    write_vector(b, values, budget, |b, value, budget| {
        write(b, value, budget, 1)
    })
}

fn write_vector<T, G: ?Sized>(
    b: &mut Builder,
    values: &[T],
    budget: &mut Budget,
    mut write: impl FnMut(&mut Builder, &T, &mut Budget) -> Result<Offset<G>>,
) -> Result<Offset<[Offset<G>]>> {
    budget.vector(values.len(), size_of::<Offset<G>>())?;
    let offsets = values
        .iter()
        .map(|value| write(b, value, budget))
        .collect::<Result<Vec<_>>>()?;
    Ok(b.create_vector(offsets.as_slice()))
}

fn read_vector<'a, T: 'a, U>(
    values: Vector<'a, planus::Result<T>>,
    max: usize,
    budget: &mut Budget,
    mut read: impl FnMut(T, &mut Budget) -> Result<U>,
) -> Result<Vec<U>>
where
    planus::Result<T>: planus::VectorRead<'a>,
{
    ensure!(values.len() <= max, "channel vector exceeds limit");
    budget.vector(values.len(), size_of::<U>())?;
    values.iter().map(|value| read(value?, budget)).collect()
}

#[cfg(test)]
mod file_request_tests {
    use super::*;
    use crate::wire::{Codec, Kind, SUPPORTED_CAPABILITIES, decode_request, encode_frame};
    use crate::{Operation, PROTOCOL_VERSION, Request};

    fn file_spec(byte_len: u64) -> AttachmentFileSpec {
        AttachmentFileSpec {
            display_name: "log.txt".into(),
            mime_type: "text/plain".into(),
            byte_len,
            download_only: true,
            alt_text: Some("Build log".into()),
        }
    }

    #[test]
    fn file_requests_round_trip_with_baseline_capabilities() {
        let channel_id = ChannelId("channel".into());
        let mut codec = Codec::new();
        for request in [
            ChannelRequest::BeginFile {
                channel_id: channel_id.clone(),
                key: "upload".into(),
                spec: file_spec(crate::bulk::MAX_BYTES),
            },
            ChannelRequest::FileStatus {
                channel_id: channel_id.clone(),
                key: "upload".into(),
            },
            ChannelRequest::ReadFile {
                channel_id,
                attachment_id: AttachmentId("attachment".into()),
            },
        ] {
            let request = Request::new(Operation::Channels { request });
            let encoded = codec.encode_request(&request).unwrap();
            let decoded = decode_request(encoded).unwrap();
            let (
                Operation::Channels { request: expected },
                Operation::Channels { request: actual },
            ) = (request.operation, decoded.operation)
            else {
                panic!("expected channel file request");
            };
            assert_eq!(actual, expected);
            let frame = encode_frame(Kind::Request, encoded).unwrap();
            assert_eq!(
                u64::from_le_bytes(frame[16..24].try_into().unwrap()),
                SUPPORTED_CAPABILITIES
            );
        }
    }

    #[test]
    fn file_request_encoder_rejects_invalid_metadata_and_references() {
        let channel_id = ChannelId("channel".into());
        let mut codec = Codec::new();
        for request in [
            ChannelRequest::BeginFile {
                channel_id: channel_id.clone(),
                key: "upload".into(),
                spec: file_spec(crate::bulk::MAX_BYTES + 1),
            },
            ChannelRequest::FileStatus {
                channel_id: channel_id.clone(),
                key: "x".repeat(MAX_ID_BYTES + 1),
            },
            ChannelRequest::ReadFile {
                channel_id,
                attachment_id: AttachmentId(String::new()),
            },
        ] {
            let request = Request::new(Operation::Channels { request });
            assert!(codec.encode_request(&request).is_err());
        }
    }

    #[test]
    fn file_request_decoder_rejects_oversized_spec() {
        let mut b = Builder::new();
        let channel = b.create_string("channel");
        let key = b.create_string("upload");
        let display_name = b.create_string("log.txt");
        let mime_type = b.create_string("text/plain");
        let spec = g::AttachmentFileSpec::create(
            &mut b,
            display_name,
            mime_type,
            crate::bulk::MAX_BYTES + 1,
            true,
            None::<Offset<str>>,
        );
        let begin = g::ChannelRequestBeginFile::create(&mut b, channel, key, spec);
        let request = g::ChannelRequest::create_channel_request_begin_file(&mut b, begin);
        let channels = g::OperationChannels::create(&mut b, request, false, false);
        let operation = g::Operation::create_operation_channels(&mut b, channels);
        let root = g::Request::create(&mut b, PROTOCOL_VERSION, operation, false, false, false);
        assert!(decode_request(b.finish(root, None)).is_err());
    }
}
