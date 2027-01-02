use super::*;
use crate::channels::*;
use planus::Offset;
use serde_json::json;

fn channel() -> ChannelId {
    ChannelId("channel".into())
}

fn participant() -> Participant {
    Participant {
        id: ParticipantId("stable-user".into()),
        kind: ParticipantKind::User,
        display_name: "User".into(),
    }
}

fn message_id() -> MessageId {
    MessageId("message".into())
}

fn source() -> Box<ChannelSource> {
    Box::new(ChannelSource {
        channel_id: ChannelId("source-channel".into()),
        message_id: MessageId("source-message".into()),
    })
}

fn attachment_id() -> AttachmentId {
    AttachmentId("attachment".into())
}

fn summary() -> ChannelSummary {
    ChannelSummary {
        id: channel(),
        workspace_id: "workspace".into(),
        name: "review".into(),
        membership: MembershipMode::WorkspaceWide,
        settings: ChannelSettings {
            user_wake: WakePolicy::AddressedOrAll,
            agent_wake: WakePolicy::AddressedOnly,
            attention_questions: true,
            attention_reports: false,
            attention_notes: true,
            agent_wake_coordinator: true,
        },
        last_sequence: 9,
        read_through: 4,
        unread_attention: true,
        direct: false,
        role_thread: None,
        unread_attention_count: 2,
        open_questions: None,
        question_change: 0,
    }
}

fn message() -> MessageSummary {
    MessageSummary {
        id: message_id(),
        sequence: 9,
        author: participant(),
        posted_at_ms: 77,
        intent: PostIntent::Question,
        mentions: vec![ParticipantId("stable-agent".into())],
        reply_to: Some(MessageId("previous".into())),
        attachments: vec![attachment_id()],
        mention_spans: Vec::new(),
        source: None,
        role: None,
        coordinator_addressee: None,
        event: None,
    }
}

fn descriptor() -> AttachmentDescriptor {
    AttachmentDescriptor {
        id: attachment_id(),
        media_type: AttachmentMediaType::Png,
        alt_text: Some("private picture".into()),
        byte_len: 3,
        file: None,
    }
}

fn file_descriptor() -> AttachmentDescriptor {
    AttachmentDescriptor {
        media_type: AttachmentMediaType::File,
        byte_len: MAX_FILE_ATTACHMENT_BYTES as u32,
        file: Some(AttachmentFile {
            session_id: "owning-session".into(),
            host_path: if cfg!(windows) {
                r"C:\private\artifact".into()
            } else {
                "/private/artifact".into()
            },
            display_name: "résumé.txt".into(),
            mime_type: "text/plain".into(),
            sha256: "0123456789abcdef".repeat(4),
            download_only: true,
        }),
        ..descriptor()
    }
}

fn native_descriptor(
    b: &mut Builder,
    descriptor: &AttachmentDescriptor,
) -> Offset<g::AttachmentDescriptor> {
    let id = b.create_string(descriptor.id.as_ref());
    let alt_text = descriptor
        .alt_text
        .as_ref()
        .map(|text| b.create_string(text));
    let file = descriptor.file.as_ref().map(|file| {
        let session_id = b.create_string(&file.session_id);
        let host_path = b.create_vector(file.host_path.as_os_str().as_encoded_bytes());
        let display_name = b.create_string(&file.display_name);
        let mime_type = b.create_string(&file.mime_type);
        let sha256 = b.create_string(&file.sha256);
        g::AttachmentFile::create(
            b,
            session_id,
            host_path,
            display_name,
            mime_type,
            sha256,
            file.download_only,
        )
    });
    g::AttachmentDescriptor::create(
        b,
        id,
        g::AttachmentMediaType::from(descriptor.media_type),
        alt_text,
        descriptor.byte_len,
        file,
    )
}

#[test]
fn positioned_attachment_writes_require_explicit_native_support() {
    let mut post = post();
    post.text = "前 [Image 1]".into();
    let attachment = post.attachments[0].clone();
    let start = "前 ".len() as u32;
    post.attachment_spans.push(ChannelAttachmentSpan {
        start,
        end: post.text.len() as u32,
        attachment_id: attachment,
    });
    let request = Request::new(Operation::Channels {
        request: ChannelRequest::Post {
            channel_id: channel(),
            post: post.clone(),
        },
    });
    let mut codec = Codec::new();
    let payload = codec.encode_request(&request).unwrap();
    let frame = encode_frame(Kind::Request, payload).unwrap();
    assert!(
        framing::frame_payload_len_with_capabilities(
            &frame[..HEADER_LEN],
            Kind::Request,
            MAX_REQUEST,
            framing::SUPPORTED_CAPABILITIES,
        )
        .is_err()
    );
    let Operation::Channels {
        request: ChannelRequest::Post { post: decoded, .. },
    } = decode_request(payload).unwrap().operation
    else {
        panic!("expected post")
    };
    assert_eq!(decoded, post);
    let mut wrong = post.clone();
    wrong.attachment_spans[0].start = 1;
    assert!(wrong.validate().is_err());
    let mut wrong = post.clone();
    wrong.attachment_spans[0].attachment_id = AttachmentId("not-part-of-post".into());
    assert!(wrong.validate().is_err());
    post.attachment_spans.push(post.attachment_spans[0].clone());
    assert!(post.validate().is_err());
}

fn renderable_message() -> ChannelMessage {
    ChannelMessage {
        attachment_spans: Vec::new(),
        message: message(),
        text: "private body\nwith Unicode \u{1f9ea}".into(),
        attachments: vec![descriptor()],
        current_delegation: None,
        author_harness: None,
        author_model: None,
        question_form: None,
        question_answer: None,
    }
}

fn cursor(sequence: u64) -> ChannelCursor {
    ChannelCursor {
        channel_id: channel(),
        sequence,
    }
}

fn catalog_cursor() -> ChannelCatalogCursor {
    ChannelCatalogCursor {
        store_id: "catalog-store".into(),
        sequence: 41,
    }
}

fn catalog_page() -> ChannelCatalogPage {
    ChannelCatalogPage {
        cursor: catalog_cursor(),
        workspace_id: "workspace".into(),
        channel_id: channel(),
    }
}

fn post() -> ChannelPost {
    ChannelPost {
        attachment_spans: Vec::new(),
        idempotency_key: "same-request".into(),
        text: "private @literal\nbody".into(),
        intent: PostIntent::Report,
        mentions: vec![ParticipantId("stable-agent".into())],
        reply_to: Some(message_id()),
        attachments: vec![attachment_id()],
        mention_spans: Vec::new(),
        source: None,
        acknowledge_reply: false,
        questions: Vec::new(),
    }
}

fn mention_binding() -> ChannelMentionBinding {
    ChannelMentionBinding {
        participant_id: ParticipantId("stable-agent".into()),
        launch_id: "selected-launch".into(),
        binding_generation: 42,
    }
}

#[test]
fn wake_policy_preserves_native_ordinals() {
    for (tag, policy) in [
        (0, g::WakePolicy::All),
        (1, g::WakePolicy::AddressedOrAll),
        (2, g::WakePolicy::AddressedOnly),
        (3, g::WakePolicy::None),
        (4, g::WakePolicy::CoordinatorFirst),
    ] {
        assert_eq!(u8::from(policy), tag);
        assert_eq!(g::WakePolicy::try_from(tag).unwrap(), policy);
    }
}

#[test]
fn coordinator_first_channel_settings_round_trip_in_json() {
    let settings = json!({
        "user_wake": "coordinator_first",
        "agent_wake": "addressed_only",
        "attention_questions": true,
        "attention_reports": false
    });
    let decoded: ChannelSettings = serde_json::from_value(settings.clone()).unwrap();
    assert_eq!(decoded.user_wake, WakePolicy::CoordinatorFirst);
    assert_eq!(serde_json::to_value(decoded).unwrap(), settings);
}

#[test]
fn legacy_channel_requests_cannot_receive_or_replace_unknown_settings() {
    let create = |user_wake| ChannelRequest::Create {
        workspace_id: "workspace".into(),
        name: "review".into(),
        membership: MembershipMode::WorkspaceWide,
        members: Vec::new(),
        settings: ChannelSettings {
            user_wake,
            ..summary().settings
        },
    };
    for (request, requires_upgrade) in [
        (
            ChannelRequest::List {
                workspace_id: "workspace".into(),
                after: None,
                limit: 1,
            },
            true,
        ),
        (
            ChannelRequest::CatalogSnapshot {
                after: None,
                limit: 1,
            },
            true,
        ),
        (
            ChannelRequest::CatalogSubscribe {
                after: catalog_cursor(),
                limit: 1,
                wait_ms: 0,
            },
            true,
        ),
        (
            ChannelRequest::SetSettings {
                channel_id: channel(),
                settings: ChannelSettings::default(),
            },
            true,
        ),
        (
            ChannelRequest::SetMembership {
                channel_id: channel(),
                membership: MembershipMode::WorkspaceWide,
                members: Vec::new(),
            },
            true,
        ),
        (
            ChannelRequest::InviteUser {
                channel_id: channel(),
                target: mention_binding(),
            },
            true,
        ),
        (create(WakePolicy::CoordinatorFirst), true),
        (create(WakePolicy::AddressedOrAll), false),
        (
            ChannelRequest::Post {
                channel_id: channel(),
                post: post(),
            },
            false,
        ),
        (
            ChannelRequest::Subscribe {
                channel_id: channel(),
                after: None,
                limit: 1,
                wait_ms: 0,
                supports_questions: false,
            },
            false,
        ),
    ] {
        let mut b = Builder::new();
        let mut budget = Budget::new(MAX_REQUEST);
        let inner = channels::write_request(&mut b, &request, &mut budget, 0).unwrap();
        // False omits the capability field, as in the pre-feature wrapper.
        let wrapper = g::OperationChannels::create(&mut b, inner, false, false);
        let operation = g::Operation::create_operation_channels(&mut b, wrapper);
        let root = g::Request::create(&mut b, PROTOCOL_VERSION, operation, false, false, false);
        let decoded = decode_request(b.finish(root, None));
        if requires_upgrade {
            let error = decoded.unwrap_err().to_string();
            assert!(error.starts_with("upgrade the Bkpr client"), "{error}");
        } else {
            let Operation::Channels { request: decoded } = decoded.unwrap().operation else {
                panic!("expected channel operation");
            };
            assert_eq!(decoded, request);
        }
    }
}

#[test]
fn agent_post_defaults_reject_lossy_settings_writes_without_blocking_older_readers() {
    let write = |settings| ChannelRequest::SetSettings {
        channel_id: channel(),
        settings,
    };
    let list = ChannelRequest::List {
        workspace_id: "workspace".into(),
        after: None,
        limit: 1,
    };
    for (request, allowed) in [(list, true), (write(ChannelSettings::default()), false)] {
        let mut b = Builder::new();
        let mut budget = Budget::new(MAX_REQUEST);
        let inner = channels::write_request(&mut b, &request, &mut budget, 0).unwrap();
        // A client that knows Coordinator first but not the newer fields.
        let wrapper = g::OperationChannels::create(&mut b, inner, true, false);
        let operation = g::Operation::create_operation_channels(&mut b, wrapper);
        let root = g::Request::create(&mut b, PROTOCOL_VERSION, operation, false, false, false);
        let decoded = decode_request(b.finish(root, None));
        assert_eq!(decoded.is_ok(), allowed);
        if let Err(error) = decoded {
            assert!(error.to_string().starts_with("upgrade the Bkpr client"));
        }
    }

    let mut codec = Codec::new();
    for (settings, required) in [
        (ChannelSettings::default(), 0),
        (
            ChannelSettings {
                attention_notes: true,
                ..Default::default()
            },
            framing::CAP_CHANNEL_AGENT_POST_DEFAULTS,
        ),
        (
            ChannelSettings {
                agent_wake_coordinator: true,
                ..Default::default()
            },
            framing::CAP_CHANNEL_AGENT_POST_DEFAULTS,
        ),
    ] {
        let request = Request::new(Operation::Channels {
            request: write(settings),
        });
        let payload = codec.encode_request(&request).unwrap();
        let frame = encode_frame(Kind::Request, payload).unwrap();
        let capabilities = u64::from_le_bytes(frame[16..HEADER_LEN].try_into().unwrap());
        assert_eq!(capabilities, SUPPORTED_CAPABILITIES | required);
        assert!(frame_payload_len(&frame[..HEADER_LEN], Kind::Request, MAX_REQUEST).is_ok());
    }
}

#[test]
fn every_channel_request_round_trips_through_authenticated_native_wrapper() {
    let mut codec = Codec::new();
    let authority = ClientAuthority {
        client_id: "client".into(),
        token: "secret".into(),
    };
    let mut annotated_post = post();
    annotated_post.mention_spans.push(ChannelMentionSpan {
        start: 8,
        end: 16,
        participant_id: mention_binding().participant_id,
    });
    for request in [
        ChannelRequest::List {
            workspace_id: "workspace".into(),
            after: Some(channel()),
            limit: 1,
        },
        ChannelRequest::ListArchivedWorkspaces {
            after: Some("workspace-previous".into()),
            limit: 2,
        },
        ChannelRequest::ListMembers {
            channel_id: channel(),
            after: Some(participant().id),
            limit: 64,
        },
        ChannelRequest::ListExplicitMembers {
            channel_id: channel(),
            after: Some(ParticipantId("inactive".into())),
            limit: 2,
        },
        ChannelRequest::UserRoster {
            workspace_id: "workspace".into(),
            channel_id: Some(channel()),
            after: Some(participant().id),
            limit: 2,
        },
        ChannelRequest::UserRoster {
            workspace_id: "workspace".into(),
            channel_id: None,
            after: None,
            limit: 2,
        },
        ChannelRequest::Create {
            workspace_id: "workspace".into(),
            name: "review".into(),
            membership: MembershipMode::Explicit,
            members: vec![participant().id],
            settings: summary().settings,
        },
        ChannelRequest::SetSettings {
            channel_id: channel(),
            settings: ChannelSettings {
                user_wake: WakePolicy::CoordinatorFirst,
                agent_wake: WakePolicy::CoordinatorFirst,
                ..ChannelSettings::default()
            },
        },
        ChannelRequest::SetSettings {
            channel_id: channel(),
            settings: ChannelSettings::default(),
        },
        ChannelRequest::SetMembership {
            channel_id: channel(),
            membership: MembershipMode::WorkspaceWide,
            members: vec![],
        },
        ChannelRequest::InviteUser {
            channel_id: channel(),
            target: mention_binding(),
        },
        ChannelRequest::Post {
            channel_id: channel(),
            post: post(),
        },
        ChannelRequest::Post {
            channel_id: channel(),
            post: ChannelPost {
                source: Some(source()),
                ..annotated_post.clone()
            },
        },
        ChannelRequest::PostUser {
            channel_id: channel(),
            post: annotated_post,
            bindings: vec![mention_binding()],
        },
        ChannelRequest::PostUserWithCoordinator {
            channel_id: channel(),
            post: post(),
            bindings: vec![mention_binding()],
            coordinator_grant_id: crate::roles::RoleGrantId("tenure".into()),
        },
        ChannelRequest::History {
            supports_attachment_spans: false,
            supports_events: false,
            supports_questions: false,
            channel_id: channel(),
            before: Some(8),
            after: None,
            limit: 16,
            supports_file_attachments: false,
        },
        ChannelRequest::History {
            supports_attachment_spans: false,
            supports_events: false,
            supports_questions: false,
            channel_id: channel(),
            before: None,
            after: Some(0),
            limit: 16,
            supports_file_attachments: true,
        },
        ChannelRequest::Read {
            supports_attachment_spans: false,
            supports_events: false,
            supports_questions: false,
            channel_id: channel(),
            message_id: message_id(),
            supports_file_attachments: true,
        },
        ChannelRequest::MarkRead {
            channel_id: channel(),
            through: 0,
        },
        ChannelRequest::Subscribe {
            channel_id: channel(),
            after: None,
            limit: 5,
            wait_ms: 0,
            supports_questions: false,
        },
        ChannelRequest::Subscribe {
            channel_id: channel(),
            after: Some(cursor(0)),
            limit: 5,
            wait_ms: MAX_WAIT_MS,
            supports_questions: false,
        },
        ChannelRequest::UploadAttachment {
            channel_id: channel(),
            upload: AttachmentUpload {
                media_type: AttachmentMediaType::Png,
                alt_text: Some("private picture".into()),
                // The receiving service, not the wire, decodes and validates the raster.
                bytes: vec![0, 255, 6],
            },
        },
        ChannelRequest::GetAttachment {
            channel_id: channel(),
            attachment_id: attachment_id(),
        },
        ChannelRequest::ResolveAttachment {
            channel_id: channel(),
            attachment_id: attachment_id(),
        },
        ChannelRequest::GetAttachmentThumbnail {
            channel_id: channel(),
            attachment_id: attachment_id(),
        },
        ChannelRequest::CatalogSnapshot {
            after: Some(catalog_page()),
            limit: 1,
        },
        ChannelRequest::CatalogSubscribe {
            after: catalog_cursor(),
            limit: 64,
            wait_ms: MAX_WAIT_MS,
        },
    ] {
        let operation = Operation::Channels {
            request: request.clone(),
        };
        let decoded =
            decode_request(codec.encode_client_request(&authority, &operation).unwrap()).unwrap();
        let Operation::Client {
            authority: actual,
            request: wrapped,
        } = decoded.operation
        else {
            panic!("expected client wrapper");
        };
        assert_eq!(authority.client_id, actual.client_id);
        assert_eq!(authority.token, actual.token);
        let Operation::Channels { request: actual } = *wrapped else {
            panic!("expected channel operation");
        };
        assert_eq!(actual, request);
        let dbg = format!("{operation:?}");
        assert!(!dbg.contains("private"));
        assert!(!dbg.contains("same-request"));
    }
}

#[test]
fn source_post_frames_fail_legacy_header_admission_without_breaking_ordinary_posts() {
    const LEGACY_CAPABILITIES: u64 = 7;

    fn check_frames(payload: &[u8], has_source: bool) -> Request {
        let mut frame = encode_frame(Kind::Request, payload).unwrap();
        let mut written = Vec::new();
        write_frame(&mut written, Kind::Request, payload).unwrap();
        assert_eq!(written, frame);
        let header = &frame[..HEADER_LEN];
        let required = u64::from_le_bytes(header[16..].try_into().unwrap());
        let expected = if has_source {
            LEGACY_CAPABILITIES | framing::CAP_CHANNEL_POST_SOURCE
        } else {
            LEGACY_CAPABILITIES
        };
        assert_eq!(required, expected);
        assert_eq!(
            frame_payload_len(header, Kind::Request, MAX_REQUEST).unwrap(),
            payload.len()
        );
        let legacy_admission = framing::frame_payload_len_with_capabilities(
            header,
            Kind::Request,
            MAX_REQUEST,
            LEGACY_CAPABILITIES,
        );
        if has_source {
            assert!(
                legacy_admission
                    .unwrap_err()
                    .to_string()
                    .contains("unsupported required native capabilities")
            );
        } else {
            assert_eq!(legacy_admission.unwrap(), payload.len());
        }

        // Source-capable agents from before the guard wrote only the baseline mask.
        frame[16..HEADER_LEN].copy_from_slice(&LEGACY_CAPABILITIES.to_le_bytes());
        let payload = read_frame(&mut frame.as_slice(), Kind::Request, MAX_REQUEST).unwrap();
        decode_request(&payload).unwrap()
    }

    let mut codec = Codec::new();
    let authority = ClientAuthority {
        client_id: "client".into(),
        token: "secret".into(),
    };
    for has_source in [false, true] {
        let request = ChannelRequest::Post {
            channel_id: channel(),
            post: ChannelPost {
                source: has_source.then(source),
                ..post()
            },
        };
        let user = Operation::Channels {
            request: request.clone(),
        };
        check_frames(
            codec.encode_client_request(&authority, &user).unwrap(),
            has_source,
        );
        check_frames(
            codec.encode_request(&Request::new(user)).unwrap(),
            has_source,
        );
        let mut fenced_post = post();
        let binding = mention_binding();
        fenced_post.mentions = vec![binding.participant_id.clone()];
        fenced_post.source = has_source.then(source);
        let fenced = ChannelRequest::PostUser {
            channel_id: channel(),
            post: fenced_post,
            bindings: vec![binding],
        };
        let user = Operation::Channels {
            request: fenced.clone(),
        };
        let decoded = check_frames(
            codec.encode_client_request(&authority, &user).unwrap(),
            has_source,
        );
        let Operation::Client {
            request: wrapped, ..
        } = decoded.operation
        else {
            panic!("expected authenticated user post");
        };
        let Operation::Channels { request: actual } = *wrapped else {
            panic!("expected fenced channel post");
        };
        assert_eq!(actual, fenced);
        let ChannelRequest::PostUser {
            channel_id,
            post: fenced_post,
            bindings,
        } = fenced
        else {
            unreachable!();
        };
        let coordinator = Operation::Channels {
            request: ChannelRequest::PostUserWithCoordinator {
                channel_id,
                post: fenced_post,
                bindings,
                coordinator_grant_id: crate::roles::RoleGrantId("tenure".into()),
            },
        };
        check_frames(
            codec
                .encode_client_request(&authority, &coordinator)
                .unwrap(),
            has_source,
        );

        let agent = Request::new(Operation::Agent {
            launch_id: "launch".into(),
            token: "secret".into(),
            guard: None,
            request: crate::AgentRequest::Channels {
                request: Box::new(request.clone()),
            },
        });
        let decoded = check_frames(codec.encode_request(&agent).unwrap(), has_source);
        let Operation::Agent {
            request: crate::AgentRequest::Channels { request: actual },
            ..
        } = decoded.operation
        else {
            panic!("expected agent channel post");
        };
        assert_eq!(*actual, request);

        let direct = Request::new(Operation::Agent {
            launch_id: "launch".into(),
            token: "secret".into(),
            guard: None,
            request: crate::AgentRequest::ChannelDirectPost {
                launch_id: "recipient".into(),
                post: Box::new(ChannelPost {
                    source: has_source.then(source),
                    ..post()
                }),
            },
        });
        let decoded = check_frames(codec.encode_request(&direct).unwrap(), has_source);
        let Operation::Agent {
            request: crate::AgentRequest::ChannelDirectPost { post, .. },
            ..
        } = decoded.operation
        else {
            panic!("expected agent direct post");
        };
        assert_eq!(post.source, has_source.then(source));
    }
}

#[test]
fn reply_ack_is_explicitly_negotiated_on_agent_posts() {
    let legacy_capabilities = SUPPORTED_CAPABILITIES
        | framing::CAP_CHANNEL_POST_SOURCE
        | framing::CAP_WORKSPACE_ROLES
        | framing::CAP_ROLE_DECISION_GENERATION
        | framing::CAP_DISPLAY_ACCESS
        | framing::CAP_DISPLAY_WHEEL_NOTCH;
    let mut codec = Codec::new();
    for (source, acknowledge_reply) in [
        (None, true),
        (Some(source()), true),
        (Some(source()), false),
    ] {
        let expected_capabilities = SUPPORTED_CAPABILITIES
            | source
                .as_ref()
                .map_or(0, |_| framing::CAP_CHANNEL_POST_SOURCE)
            | if acknowledge_reply {
                framing::CAP_CHANNEL_REPLY_ACK
            } else {
                0
            };
        let post = ChannelPost {
            source,
            acknowledge_reply,
            ..post()
        };
        let json = serde_json::to_value(&post).unwrap();
        assert_eq!(
            json.get("acknowledge_reply")
                .and_then(serde_json::Value::as_bool),
            acknowledge_reply.then_some(true),
        );
        assert_eq!(serde_json::from_value::<ChannelPost>(json).unwrap(), post);
        for request in [
            crate::AgentRequest::Channels {
                request: Box::new(ChannelRequest::Post {
                    channel_id: channel(),
                    post: post.clone(),
                }),
            },
            crate::AgentRequest::ChannelDirectPost {
                launch_id: "recipient".into(),
                post: Box::new(post.clone()),
            },
        ] {
            let request = Request::new(Operation::Agent {
                launch_id: "launch".into(),
                token: "secret".into(),
                guard: None,
                request,
            });
            let payload = codec.encode_request(&request).unwrap();
            let frame = encode_frame(Kind::Request, payload).unwrap();
            let header = &frame[..HEADER_LEN];
            assert_eq!(
                u64::from_le_bytes(header[16..24].try_into().unwrap()),
                expected_capabilities,
            );
            assert_eq!(
                frame_payload_len(header, Kind::Request, MAX_REQUEST).unwrap(),
                payload.len()
            );
            assert_eq!(
                framing::frame_payload_len_with_capabilities(
                    header,
                    Kind::Request,
                    MAX_REQUEST,
                    legacy_capabilities,
                )
                .is_err(),
                acknowledge_reply,
            );
            assert_eq!(
                serde_json::to_value(decode_request(payload).unwrap()).unwrap(),
                serde_json::to_value(&request).unwrap(),
            );
        }
    }

    let mut post = ChannelPost {
        acknowledge_reply: true,
        ..post()
    };
    assert!(
        ChannelRequest::PostUser {
            channel_id: channel(),
            post: post.clone(),
            bindings: Vec::new(),
        }
        .validate()
        .is_err()
    );
    post.reply_to = None;
    assert!(
        post.validate()
            .unwrap_err()
            .to_string()
            .contains("requires reply_to")
    );
}

#[test]
fn every_channel_response_round_trips_and_owned_fetch_shares_wire_storage() {
    let attachment = descriptor();
    let mut codec = Codec::new();
    let mut annotated_message = renderable_message();
    annotated_message
        .message
        .mention_spans
        .push(resolved_span(0, 7));
    annotated_message.message.source = Some(source());
    let mut coordinator_first = summary();
    coordinator_first.settings.user_wake = WakePolicy::CoordinatorFirst;
    for response in [
        ChannelResponse::Listed {
            channels: vec![coordinator_first],
            next_after: Some(channel()),
        },
        ChannelResponse::ArchivedWorkspaces {
            workspace_ids: vec!["workspace-archive".into()],
            next_after: Some("workspace-archive".into()),
        },
        ChannelResponse::Members {
            participants: vec![participant()],
            next_after: None,
        },
        ChannelResponse::UserRoster {
            participants: vec![
                ChannelRosterEntry {
                    participant: Participant {
                        id: mention_binding().participant_id,
                        kind: ParticipantKind::Agent,
                        display_name: "Agent".into(),
                    },
                    binding: Some(mention_binding()),
                    role: None,
                    model: Some(test_model()),
                },
                ChannelRosterEntry {
                    participant: participant(),
                    binding: None,
                    role: None,
                    model: None,
                },
            ],
            next_after: Some(participant().id),
        },
        ChannelResponse::ExplicitMembers {
            members: vec![ParticipantId("inactive".into())],
            next_after: Some(ParticipantId("inactive".into())),
        },
        ChannelResponse::Channel { channel: summary() },
        ChannelResponse::Posted {
            channel_id: Some(channel()),
            message: message(),
            wake_count: 0,
            attention: false,
            reply_ack: None,
        },
        ChannelResponse::Posted {
            channel_id: Some(channel()),
            message: annotated_message.message.clone(),
            wake_count: 2,
            attention: true,
            reply_ack: None,
        },
        ChannelResponse::Posted {
            channel_id: None,
            message: message(),
            wake_count: 0,
            attention: false,
            reply_ack: None,
        },
        ChannelResponse::Posted {
            channel_id: Some(channel()),
            message: MessageSummary {
                reply_to: Some(MessageId("parent".into())),
                ..message()
            },
            wake_count: 1,
            attention: false,
            reply_ack: Some(ChannelReplyAck {
                message_id: MessageId("parent".into()),
                acknowledged: false,
            }),
        },
        ChannelResponse::History {
            supports_attachment_spans: false,
            messages: vec![annotated_message.clone()],
            next_before: Some(9),
            next_after: Some(9),
            cursor: cursor(11),
        },
        ChannelResponse::Message {
            message: Box::new(annotated_message),
        },
        ChannelResponse::ReadPosition { through: 4 },
        ChannelResponse::Changes {
            cursor: cursor(11),
            changes: vec![ChannelChange {
                sequence: 10,
                kind: ChannelChangeKind::Post,
                message_id: None,
            }],
            more: true,
            status: ChannelSubscriptionStatus::Active,
        },
        ChannelResponse::Changes {
            cursor: cursor(11),
            changes: Vec::new(),
            more: false,
            status: ChannelSubscriptionStatus::Closed,
        },
        ChannelResponse::AttachmentUploaded {
            attachment: attachment.clone(),
        },
        ChannelResponse::Attachment {
            attachment,
            bytes: bytes::Bytes::from_static(&[0, 255, 6]),
        },
        ChannelResponse::AttachmentResolved {
            attachment: file_descriptor(),
        },
        ChannelResponse::AttachmentThumbnail {
            attachment_id: attachment_id(),
            bytes: Some(bytes::Bytes::from_static(&[0, 255, 6])),
        },
        ChannelResponse::AttachmentThumbnail {
            attachment_id: attachment_id(),
            bytes: None,
        },
        ChannelResponse::CatalogSnapshot {
            channels: vec![summary()],
            cursor: catalog_cursor(),
            next_after: Some(catalog_page()),
        },
        ChannelResponse::CatalogChanges {
            cursor: catalog_cursor(),
            changes: vec![
                ChannelCatalogChange::Upsert { channel: summary() },
                ChannelCatalogChange::WorkspaceClosed {
                    workspace_id: "closed-workspace".into(),
                },
            ],
            more: true,
        },
        ChannelResponse::CatalogReset {},
    ] {
        assert!(!format!("{response:?}").contains("private"));
        let response = reply(response);
        let wire = codec.encode_response(&response).unwrap().to_vec();
        let wire_start = wire.as_ptr() as usize;
        let wire_end = wire_start + wire.len();
        let decoded = decode_response_owned(wire).unwrap();
        let Some(Payload::Channels(expected)) = response.result else {
            unreachable!()
        };
        let Some(Payload::Channels(actual)) = decoded.result else {
            panic!("expected channel response")
        };
        assert_eq!(actual, expected);
        let retained = match &actual {
            ChannelResponse::Attachment { bytes, .. } => Some(bytes),
            ChannelResponse::AttachmentThumbnail { bytes, .. } => bytes.as_ref(),
            _ => None,
        };
        if let Some(bytes) = retained {
            let start = bytes.as_ptr() as usize;
            assert!(wire_start <= start && start + bytes.len() <= wire_end);
        }
    }
}

#[test]
fn native_channel_summary_omitted_unread_count_decodes_as_zero_with_legacy_flag() {
    let mut channel = summary();
    channel.unread_attention_count = 0;
    let response = reply(ChannelResponse::Listed {
        channels: vec![channel],
        next_after: None,
    });
    let mut codec = Codec::new();
    let decoded = decode_response(codec.encode_response(&response).unwrap()).unwrap();
    let Some(Payload::Channels(ChannelResponse::Listed { channels, .. })) = decoded.result else {
        panic!("expected native channel list");
    };
    assert!(channels[0].unread_attention);
    assert_eq!(channels[0].unread_attention_count, 0);
}

#[test]
fn native_channel_summary_rejects_inconsistent_unread_attention_counts() {
    for (unread_attention, count, expected) in [
        (true, 6u32, "invalid unread attention count"),
        (
            false,
            1u32,
            "unread attention count requires unread attention",
        ),
    ] {
        let bad = ChannelSummary {
            last_sequence: 9,
            read_through: 4,
            unread_attention,
            unread_attention_count: count,
            open_questions: None,
            question_change: 0,
            ..summary()
        };
        let mut codec = Codec::new();
        let error = codec
            .encode_response(&reply(ChannelResponse::Listed {
                channels: vec![bad],
                next_after: None,
            }))
            .unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");

        let mut b = Builder::new();
        let id = b.create_string("channel");
        let workspace = b.create_string("workspace");
        let name = b.create_string("review");
        let settings = g::ChannelSettings::create(
            &mut b,
            g::WakePolicy::AddressedOrAll,
            g::WakePolicy::AddressedOnly,
            true,
            false,
            false,
            false,
        );
        let summary_offset = g::ChannelSummary::create(
            &mut b,
            id,
            workspace,
            name,
            g::MembershipMode::WorkspaceWide,
            settings,
            9u64,
            4u64,
            unread_attention,
            false,
            None::<Offset<g::RoleThread>>,
            count,
            None::<Offset<g::OpenQuestions>>,
            0,
        );
        let channels = b.create_vector([summary_offset]);
        let listed = g::ChannelResponseListed::create(&mut b, channels, None::<Offset<str>>);
        let response = g::ChannelResponse::create_channel_response_listed(&mut b, listed);
        let error = decode_native_channel_response(&mut b, response).unwrap_err();
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn direct_channel_summary_round_trips_and_legacy_json_defaults_to_shared() {
    let mut channel = summary();
    let legacy = serde_json::to_value(&channel).unwrap();
    assert!(legacy.get("direct").is_none());
    assert_eq!(
        serde_json::from_value::<ChannelSummary>(legacy).unwrap(),
        channel
    );
    let mut missing_count = serde_json::to_value(&channel).unwrap();
    missing_count
        .as_object_mut()
        .unwrap()
        .remove("unread_attention_count");
    assert_eq!(
        serde_json::from_value::<ChannelSummary>(missing_count).unwrap(),
        ChannelSummary {
            unread_attention_count: 0,
            open_questions: None,
            question_change: 0,
            ..channel.clone()
        }
    );
    channel.unread_attention_count = 0;
    let zero = serde_json::to_value(&channel).unwrap();
    assert!(zero.get("unread_attention_count").is_none());
    channel.unread_attention_count = 2;

    channel.direct = true;
    channel.membership = MembershipMode::Explicit;
    let diagnostic = serde_json::to_value(&channel).unwrap();
    assert_eq!(diagnostic["direct"], true);
    assert_eq!(
        serde_json::from_value::<ChannelSummary>(diagnostic).unwrap(),
        channel
    );

    let response = reply(ChannelResponse::Listed {
        channels: vec![channel],
        next_after: None,
    });
    let mut codec = Codec::new();
    let decoded = decode_response(codec.encode_response(&response).unwrap()).unwrap();
    let Some(Payload::Channels(ChannelResponse::Listed { channels, .. })) = decoded.result else {
        panic!("expected native channel list")
    };
    assert!(channels[0].direct);
    assert_eq!(channels[0].membership, MembershipMode::Explicit);
}

#[test]
fn native_retained_body_preserves_direct_size_and_text_without_widening_post_requests() {
    let mut message = renderable_message();
    message.text = "x".repeat(MAX_DIRECT_MESSAGE_BYTES - 1);
    message.text.push('\r');
    let retained = reply(ChannelResponse::Message {
        message: Box::new(message.clone()),
    });
    let mut codec = Codec::new();
    let decoded = decode_response(codec.encode_response(&retained).unwrap()).unwrap();
    let Some(Payload::Channels(ChannelResponse::Message { message: actual })) = decoded.result
    else {
        panic!("expected native channel message")
    };
    assert_eq!(*actual, message);

    let mut post = post();
    post.text = "x".repeat(MAX_POST_BYTES + 1);
    assert!(
        ChannelRequest::Post {
            channel_id: channel(),
            post,
        }
        .validate()
        .is_err()
    );

    message.text.push('x');
    let oversized = reply(ChannelResponse::Message {
        message: Box::new(message),
    });
    let error = codec.encode_response(&oversized).unwrap_err().to_string();
    assert!(error.contains("retained channel message exceeds byte limit"));
}

fn reply(response: ChannelResponse) -> Response {
    Response {
        version: PROTOCOL_VERSION,
        ok: true,
        result: Some(Payload::Channels(response)),
        error: None,
        failure: None,
    }
}

#[test]
fn channel_validation_rejects_client_authorship_and_invalid_reference_shapes() {
    assert!(
        serde_json::from_value::<ChannelRequest>(json!({
            "method": "mark_read", "channel_id": "channel", "through": 1, "actor": "user"
        }))
        .is_err()
    );
    let decoded: ChannelRequest = serde_json::from_value(json!({
        "method": "post",
        "channel_id": "channel",
        "post": {"idempotency_key": "note", "text": "hello @literal"}
    }))
    .unwrap();
    let ChannelRequest::Post { post: note, .. } = decoded else {
        unreachable!()
    };
    assert_eq!(note.intent, PostIntent::Note);
    assert!(note.mentions.is_empty());
    assert!(note.attachments.is_empty());
    assert!(note.source.is_none());
    assert!(serde_json::to_value(note).unwrap().get("source").is_none());

    let mut duplicate = post();
    duplicate.mentions.push(duplicate.mentions[0].clone());
    let mut escapes = post();
    escapes.text = "text\u{1b}[0m".into();
    let mut codec = Codec::new();
    for request in [
        ChannelRequest::SetMembership {
            channel_id: channel(),
            membership: MembershipMode::WorkspaceWide,
            members: vec![participant().id],
        },
        ChannelRequest::InviteUser {
            channel_id: channel(),
            target: ChannelMentionBinding {
                binding_generation: 0,
                ..mention_binding()
            },
        },
        ChannelRequest::PostUserWithCoordinator {
            channel_id: channel(),
            post: post(),
            bindings: vec![],
            coordinator_grant_id: crate::roles::RoleGrantId("tenure".into()),
        },
        ChannelRequest::Post {
            channel_id: channel(),
            post: duplicate,
        },
        ChannelRequest::Post {
            channel_id: channel(),
            post: escapes,
        },
        ChannelRequest::PostUser {
            channel_id: channel(),
            post: post(),
            bindings: vec![ChannelMentionBinding {
                binding_generation: 0,
                ..mention_binding()
            }],
        },
        ChannelRequest::PostUser {
            channel_id: channel(),
            post: post(),
            bindings: vec![ChannelMentionBinding {
                participant_id: ParticipantId("different-agent".into()),
                ..mention_binding()
            }],
        },
        ChannelRequest::PostUser {
            channel_id: channel(),
            post: {
                let mut post = post();
                post.mentions.push(participant().id);
                post
            },
            bindings: vec![mention_binding(), mention_binding()],
        },
        ChannelRequest::UserRoster {
            workspace_id: "workspace".into(),
            channel_id: Some(ChannelId(String::new())),
            after: None,
            limit: 1,
        },
        ChannelRequest::Subscribe {
            channel_id: channel(),
            after: Some(ChannelCursor {
                channel_id: ChannelId("other".into()),
                sequence: 0,
            }),
            limit: 1,
            wait_ms: 0,
            supports_questions: false,
        },
        ChannelRequest::Subscribe {
            channel_id: channel(),
            after: None,
            limit: 1,
            wait_ms: MAX_WAIT_MS + 1,
            supports_questions: false,
        },
        ChannelRequest::History {
            supports_attachment_spans: false,
            supports_events: false,
            supports_questions: false,
            channel_id: channel(),
            before: None,
            after: None,
            limit: MAX_PAGE_LIMIT + 1,
            supports_file_attachments: false,
        },
        ChannelRequest::History {
            supports_attachment_spans: false,
            supports_events: false,
            supports_questions: false,
            channel_id: channel(),
            before: Some(9),
            after: Some(0),
            limit: 1,
            supports_file_attachments: false,
        },
        ChannelRequest::History {
            supports_attachment_spans: false,
            supports_events: false,
            supports_questions: false,
            channel_id: channel(),
            before: Some(0),
            after: None,
            limit: 1,
            supports_file_attachments: false,
        },
        ChannelRequest::ListArchivedWorkspaces {
            after: Some(String::new()),
            limit: 1,
        },
        ChannelRequest::ListExplicitMembers {
            channel_id: channel(),
            after: None,
            limit: 0,
        },
        ChannelRequest::UploadAttachment {
            channel_id: channel(),
            upload: AttachmentUpload {
                media_type: AttachmentMediaType::Png,
                alt_text: None,
                bytes: vec![],
            },
        },
    ] {
        assert!(
            codec
                .encode_request(&Request::new(Operation::Channels { request }))
                .is_err()
        );
    }
}

#[test]
fn channel_source_requires_only_two_exact_bounded_ids() {
    assert!(
        serde_json::from_value::<ChannelSource>(json!({
            "channel_id": "channel", "message_id": "message", "text": "extra"
        }))
        .is_err()
    );
    assert!(serde_json::from_value::<ChannelSource>(json!({"channel_id": "channel"})).is_err());

    let too_long = "é".repeat(MAX_ID_BYTES / 2 + 1);
    let mut codec = Codec::new();
    for (channel_id, message_id) in [
        ("#desk", "message"),
        ("#team", "message"),
        ("", "message"),
        (too_long.as_str(), "message"),
        ("channel", ""),
        ("channel", too_long.as_str()),
        ("channel", "message\n"),
    ] {
        let reference = Box::new(ChannelSource {
            channel_id: ChannelId(channel_id.into()),
            message_id: MessageId(message_id.into()),
        });
        let request = ChannelRequest::Post {
            channel_id: channel(),
            post: ChannelPost {
                source: Some(reference.clone()),
                ..post()
            },
        };
        assert!(request.validate().is_err());
        assert!(
            codec
                .encode_response(&reply(ChannelResponse::Posted {
                    channel_id: Some(channel()),
                    message: MessageSummary {
                        source: Some(reference),
                        ..message()
                    },
                    wake_count: 0,
                    attention: false,
                    reply_ack: None,
                }))
                .is_err()
        );

        let mut b = Builder::new();
        let source_channel = b.create_string(channel_id);
        let source_message = b.create_string(message_id);
        let source = g::ChannelSource::create(&mut b, source_channel, source_message);
        let channel = b.create_string("channel");
        let empty_ids = b.create_vector([] as [Offset<str>; 0]);
        let post = g::ChannelPost::create(
            &mut b,
            channel,
            channel,
            g::PostIntent::Note,
            empty_ids,
            None::<Offset<str>>,
            empty_ids,
            None::<Offset<[Offset<g::ChannelMentionSpan>]>>,
            Some(source),
            false,
            None::<Offset<[Offset<g::ChannelAttachmentSpan>]>>,
            None::<Offset<[Offset<g::Question>]>>,
        );
        let post = g::ChannelRequestPost::create(&mut b, channel, post);
        let request = g::ChannelRequest::create_channel_request_post(&mut b, post);
        let channels = g::OperationChannels::create(&mut b, request, false, false);
        let operation = g::Operation::create_operation_channels(&mut b, channels);
        let root = g::Request::create(&mut b, PROTOCOL_VERSION, operation, false, false, false);
        assert!(decode_request(b.finish(root, None)).is_err());
    }
}

#[test]
fn malformed_native_channel_vectors_fail_before_expansion() {
    let mut b = Builder::new();
    let channel = b.create_string("channel");
    let aliased_member = b.create_string("participant");
    let members = b.create_vector([aliased_member; MAX_MEMBERS + 1]);
    let membership = g::ChannelRequestSetMembership::create(
        &mut b,
        channel,
        g::MembershipMode::Explicit,
        members,
    );
    let request = g::ChannelRequest::create_channel_request_set_membership(&mut b, membership);
    let channels = g::OperationChannels::create(&mut b, request, true, true);
    let operation = g::Operation::create_operation_channels(&mut b, channels);
    assert_eq!(operation.tag(), 36);
    let root = g::Request::create(&mut b, PROTOCOL_VERSION, operation, false, false, false);
    let encoded = b.finish(root, None);
    let mut charged = 0;
    let error = decode_request_charged(encoded, &mut |bytes| {
        charged += bytes;
        Ok(())
    })
    .unwrap_err();
    assert!(error.to_string().contains("channel vector exceeds limit"));
    assert!(
        charged < 512,
        "charged {charged} before rejecting the aliased vector"
    );
}

#[test]
fn native_fenced_user_post_rejects_missing_generation_without_becoming_legacy_post() {
    let mut b = Builder::new();
    let channel = b.create_string("channel");
    let key = b.create_string("key");
    let text = b.create_string("@agent");
    let participant = b.create_string("agent");
    let launch = b.create_string("launch");
    let mentions = b.create_vector([participant]);
    let attachments = b.create_vector([] as [Offset<str>; 0]);
    let post = g::ChannelPost::create(
        &mut b,
        key,
        text,
        g::PostIntent::Note,
        mentions,
        None::<Offset<str>>,
        attachments,
        None::<Offset<[Offset<g::ChannelMentionSpan>]>>,
        None::<Offset<g::ChannelSource>>,
        false,
        None::<Offset<[Offset<g::ChannelAttachmentSpan>]>>,
        None::<Offset<[Offset<g::Question>]>>,
    );
    let binding = g::ChannelMentionBinding::create(&mut b, participant, launch, 0);
    let bindings = b.create_vector([binding]);
    let post = g::ChannelRequestPostUser::create(&mut b, channel, post, bindings);
    let request = g::ChannelRequest::create_channel_request_post_user(&mut b, post);
    assert_eq!(request.tag(), 18);
    let channels = g::OperationChannels::create(&mut b, request, false, false);
    let operation = g::Operation::create_operation_channels(&mut b, channels);
    let root = g::Request::create(&mut b, PROTOCOL_VERSION, operation, false, false, false);
    let error = decode_request(b.finish(root, None)).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("missing channel mention binding generation")
    );
}

#[test]
fn native_fetch_rejects_descriptor_size_mismatch() {
    let mut b = Builder::new();
    let id = b.create_string("attachment");
    let attachment = g::AttachmentDescriptor::create(
        &mut b,
        id,
        g::AttachmentMediaType::Png,
        None::<Offset<str>>,
        2,
        None::<Offset<g::AttachmentFile>>,
    );
    let bytes = b.create_vector([0u8, 255, 6]);
    let response = g::ChannelResponseAttachment::create(&mut b, attachment, bytes);
    let response = g::ChannelResponse::create_channel_response_attachment(&mut b, response);
    let error = decode_native_channel_response(&mut b, response).unwrap_err();
    assert!(error.contains("attachment size mismatch"));
}

#[test]
fn legacy_channel_byte_paths_reject_bulk_files() {
    let request = ChannelRequest::UploadAttachment {
        channel_id: channel(),
        upload: AttachmentUpload {
            media_type: AttachmentMediaType::File,
            alt_text: None,
            bytes: vec![0],
        },
    };
    let mut codec = Codec::new();
    assert!(serde_json::to_value(&request).is_err());
    assert!(
        serde_json::from_value::<ChannelRequest>(json!({
            "method": "upload_attachment",
            "channel_id": channel(),
            "upload": { "media_type": "file", "bytes": "AA==" }
        }))
        .is_err()
    );
    assert!(
        codec
            .encode_request(&Request::new(Operation::Channels { request }))
            .is_err()
    );

    let mut b = Builder::new();
    let channel = b.create_string("channel");
    let bytes = b.create_vector([0u8]);
    let request = g::ChannelRequestUploadAttachment::create(
        &mut b,
        channel,
        g::AttachmentMediaType::File,
        None::<Offset<str>>,
        bytes,
    );
    let request = g::ChannelRequest::create_channel_request_upload_attachment(&mut b, request);
    let operation = g::OperationChannels::create(&mut b, request, false, false);
    let operation = g::Operation::create_operation_channels(&mut b, operation);
    let root = g::Request::create(&mut b, PROTOCOL_VERSION, operation, false, false, false);
    assert!(
        decode_request(b.finish(root, None))
            .unwrap_err()
            .to_string()
            .contains("only PNG")
    );

    let mut attachment = file_descriptor();
    attachment.byte_len = 1;
    let response = ChannelResponse::Attachment {
        attachment: attachment.clone(),
        bytes: bytes::Bytes::from_static(&[0]),
    };
    assert!(serde_json::to_value(&response).is_err());
    assert!(
        serde_json::from_value::<ChannelResponse>(json!({
            "kind": "attachment", "attachment": attachment, "bytes": "AA=="
        }))
        .is_err()
    );
    assert!(codec.encode_response(&reply(response)).is_err());

    b.clear();
    let descriptor = native_descriptor(&mut b, &attachment);
    let bytes = b.create_vector([0u8]);
    let response = g::ChannelResponseAttachment::create(&mut b, descriptor, bytes);
    let response = g::ChannelResponse::create_channel_response_attachment(&mut b, response);
    assert!(
        decode_native_channel_response(&mut b, response)
            .unwrap_err()
            .contains("only PNG")
    );

    assert!(
        serde_json::from_value::<ChannelResponse>(json!({
            "kind": "attachment_uploaded", "attachment": attachment,
        }))
        .unwrap_err()
        .to_string()
        .contains("only PNG")
    );
    let response = ChannelResponse::AttachmentUploaded { attachment };
    assert!(
        serde_json::to_value(&response)
            .unwrap_err()
            .to_string()
            .contains("only PNG")
    );
}

#[test]
fn file_descriptor_requires_bounded_complete_metadata() {
    let valid = file_descriptor();
    let mut malformed = Vec::new();
    let mut missing = valid.clone();
    missing.file = None;
    malformed.push(missing);
    let mut too_large = valid.clone();
    too_large.byte_len += 1;
    malformed.push(too_large);
    let mut relative = valid.clone();
    relative.file.as_mut().unwrap().host_path = "relative/artifact".into();
    malformed.push(relative);
    let mut embedded_nul = valid.clone();
    embedded_nul
        .file
        .as_mut()
        .unwrap()
        .host_path
        .push("nul\0path");
    malformed.push(embedded_nul);
    let mut long_path = valid.clone();
    long_path
        .file
        .as_mut()
        .unwrap()
        .host_path
        .push("x".repeat(MAX_FILE_PATH_BYTES));
    malformed.push(long_path);
    let mut bad_digest = valid.clone();
    bad_digest
        .file
        .as_mut()
        .unwrap()
        .sha256
        .make_ascii_uppercase();
    malformed.push(bad_digest);
    let mut bad_session = valid.clone();
    bad_session.file.as_mut().unwrap().session_id.clear();
    malformed.push(bad_session);

    let mut codec = Codec::new();
    let mut b = Builder::new();
    for attachment in malformed {
        let json = serde_json::to_string(&attachment).unwrap();
        assert!(serde_json::from_str::<AttachmentDescriptor>(&json).is_err());
        b.clear();
        let raw = native_descriptor(&mut b, &attachment);
        let response = g::ChannelResponseAttachmentResolved::create(&mut b, raw);
        let response =
            g::ChannelResponse::create_channel_response_attachment_resolved(&mut b, response);
        assert_eq!(response.tag(), 17);
        assert!(decode_native_channel_response(&mut b, response).is_err());
        assert!(
            codec
                .encode_response(&reply(ChannelResponse::AttachmentResolved { attachment }))
                .is_err()
        );
    }

    for byte_len in [0, MAX_FILE_ATTACHMENT_BYTES as u32] {
        let response = reply(ChannelResponse::AttachmentResolved {
            attachment: AttachmentDescriptor {
                byte_len,
                ..valid.clone()
            },
        });
        let actual = decode_response(codec.encode_response(&response).unwrap()).unwrap();
        let Some(Payload::Channels(ChannelResponse::AttachmentResolved { attachment })) =
            actual.result
        else {
            panic!("expected resolved file descriptor");
        };
        assert_eq!(attachment.byte_len, byte_len);
        assert_eq!(attachment.file, valid.file);
    }
}

#[test]
fn resolved_png_requires_host_local_metadata() {
    let attachment = descriptor();
    let mut b = Builder::new();
    let raw = native_descriptor(&mut b, &attachment);
    let raw = g::ChannelResponseAttachmentResolved::create(&mut b, raw);
    let raw = g::ChannelResponse::create_channel_response_attachment_resolved(&mut b, raw);
    assert!(decode_native_channel_response(&mut b, raw).is_err());
    assert!(
        serde_json::from_value::<ChannelResponse>(json!({
            "kind": "attachment_resolved", "attachment": attachment,
        }))
        .is_err()
    );

    let mut codec = Codec::new();
    let unresolved = ChannelResponse::AttachmentResolved {
        attachment: attachment.clone(),
    };
    assert!(serde_json::to_value(&unresolved).is_err());
    assert!(codec.encode_response(&reply(unresolved)).is_err());

    let response = ChannelResponse::AttachmentResolved {
        attachment: AttachmentDescriptor {
            file: file_descriptor().file,
            ..attachment
        },
    };
    let json = serde_json::to_value(&response).unwrap();
    let decoded = serde_json::from_value::<ChannelResponse>(json).unwrap();
    assert_eq!(decoded, response);
    let wire = codec.encode_response(&reply(response.clone())).unwrap();
    let Some(Payload::Channels(decoded)) = decode_response(wire).unwrap().result else {
        panic!("expected resolved PNG descriptor")
    };
    assert_eq!(decoded, response);
}

#[test]
fn file_metadata_validation_applies_before_reserving() {
    for name in ["", "   ", ".", "..", "../report", r"a\b", "bad\nname"] {
        assert!(valid_file_metadata(name, "text/plain").is_err());
    }
    assert!(valid_file_metadata(&"x".repeat(256), "text/plain").is_err());
    for mime in [
        "",
        "text",
        "text/",
        "/plain",
        "text/pläin",
        "text/plain; charset=UTF-8",
        "text/*",
    ] {
        assert!(valid_file_metadata("report.txt", mime).is_err());
    }
    assert!(valid_file_metadata("report.json", "application/vnd.bkpr+json").is_ok());
    let mut spec = AttachmentFileSpec {
        display_name: "résumé.txt".into(),
        mime_type: "text/plain".into(),
        byte_len: MAX_FILE_ATTACHMENT_BYTES,
        download_only: true,
        alt_text: Some("x".repeat(MAX_ALT_TEXT_BYTES)),
    };
    assert!(spec.validate().is_ok());
    spec.byte_len += 1;
    assert!(spec.validate().is_err());
    spec.byte_len = 0;
    spec.alt_text.as_mut().unwrap().push('x');
    assert!(spec.validate().is_err());
    spec.alt_text = None;
    assert!(spec.validate().is_ok());
}

#[test]
fn legacy_attachment_json_and_read_requests_omit_the_extension() {
    let old_json = json!({
        "id": attachment_id(),
        "media_type": "image/png",
        "alt_text": "private picture",
        "byte_len": 3,
    });
    assert_eq!(serde_json::to_value(descriptor()).unwrap(), old_json);
    let receipt = ChannelResponse::AttachmentUploaded {
        attachment: descriptor(),
    };
    let receipt_json = json!({ "kind": "attachment_uploaded", "attachment": old_json });
    assert_eq!(serde_json::to_value(&receipt).unwrap(), receipt_json);
    assert_eq!(
        serde_json::from_value::<ChannelResponse>(receipt_json).unwrap(),
        receipt
    );
    assert_eq!(
        serde_json::from_value::<AttachmentDescriptor>(old_json).unwrap(),
        descriptor()
    );
    for (legacy, legacy_request) in [
        (
            json!({ "method": "history", "channel_id": channel(), "limit": 1 }),
            ChannelRequest::History {
                supports_attachment_spans: false,
                supports_events: false,
                supports_questions: false,
                channel_id: channel(),
                before: None,
                after: None,
                limit: 1,
                supports_file_attachments: false,
            },
        ),
        (
            json!({ "method": "read", "channel_id": channel(), "message_id": message_id() }),
            ChannelRequest::Read {
                supports_attachment_spans: false,
                supports_events: false,
                supports_questions: false,
                channel_id: channel(),
                message_id: message_id(),
                supports_file_attachments: false,
            },
        ),
    ] {
        assert_eq!(
            serde_json::from_value::<ChannelRequest>(legacy).unwrap(),
            legacy_request
        );
        assert!(
            serde_json::to_value(&legacy_request)
                .unwrap()
                .get("supports_file_attachments")
                .is_none()
        );
    }
}

#[test]
fn attachment_upload_receipt_json_rejects_invalid_png_descriptor() {
    let attachment = AttachmentDescriptor {
        byte_len: 0,
        ..descriptor()
    };
    assert!(
        serde_json::from_value::<ChannelResponse>(json!({
            "kind": "attachment_uploaded", "attachment": attachment,
        }))
        .is_err()
    );
    assert!(serde_json::to_value(ChannelResponse::AttachmentUploaded { attachment }).is_err());
}

#[test]
fn resolve_attachment_appends_an_observational_native_request() {
    let mut b = Builder::new();
    let channel = b.create_string("channel");
    let attachment = b.create_string("attachment");
    let request = g::ChannelRequestResolveAttachment::create(&mut b, channel, attachment);
    let request = g::ChannelRequest::create_channel_request_resolve_attachment(&mut b, request);
    assert_eq!(request.tag(), 21);
    let operation = g::OperationChannels::create(&mut b, request, false, false);
    let operation = g::Operation::create_operation_channels(&mut b, operation);
    let root = g::Request::create(&mut b, PROTOCOL_VERSION, operation, false, false, false);
    let Operation::Channels { request } = decode_request(b.finish(root, None)).unwrap().operation
    else {
        panic!("expected channel operation");
    };
    assert!(request.is_observational());
    assert_eq!(
        request,
        ChannelRequest::ResolveAttachment {
            channel_id: ChannelId("channel".into()),
            attachment_id: attachment_id(),
        }
    );
}

#[test]
fn thumbnail_request_appends_an_observational_native_request() {
    let mut b = Builder::new();
    let channel_id = b.create_string("channel");
    let attachment = b.create_string("attachment");
    let request = g::ChannelRequestGetAttachmentThumbnail::create(&mut b, channel_id, attachment);
    let request =
        g::ChannelRequest::create_channel_request_get_attachment_thumbnail(&mut b, request);
    assert_eq!(request.tag(), 25);
    let operation = g::OperationChannels::create(&mut b, request, false, false);
    let operation = g::Operation::create_operation_channels(&mut b, operation);
    let root = g::Request::create(&mut b, PROTOCOL_VERSION, operation, false, false, false);
    let Operation::Channels { request } = decode_request(b.finish(root, None)).unwrap().operation
    else {
        panic!("expected channel operation");
    };
    assert!(request.is_observational());
    assert_eq!(
        request,
        ChannelRequest::GetAttachmentThumbnail {
            channel_id: channel(),
            attachment_id: attachment_id(),
        }
    );
}

#[cfg(unix)]
#[test]
fn resolved_file_preserves_non_utf8_host_path_in_native_and_json() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    let mut attachment = file_descriptor();
    let raw_path = b"/private/artifact-\xff";
    let file = attachment.file.as_mut().unwrap();
    file.host_path = OsString::from_vec(raw_path.to_vec()).into();
    assert!(!format!("{file:?}").contains("private"));
    let resolved = ChannelResponse::AttachmentResolved { attachment };
    let json = serde_json::to_value(&resolved).unwrap();
    assert_eq!(
        json["attachment"]["file"]["host_path"]["unix_bytes"],
        json!(raw_path)
    );
    assert!(json.get("bytes").is_none());
    assert_eq!(
        serde_json::from_value::<ChannelResponse>(json).unwrap(),
        resolved
    );

    let mut codec = Codec::new();
    let wire = codec.encode_response(&reply(resolved.clone())).unwrap();
    assert!(wire.windows(raw_path.len()).any(|part| part == raw_path));
    let Some(Payload::Channels(actual)) = decode_response(wire).unwrap().result else {
        panic!("expected resolved file descriptor");
    };
    assert_eq!(actual, resolved);
}

#[test]
fn native_history_budgets_each_expanded_file_descriptor() {
    let mut row = renderable_message();
    row.attachments[0] = file_descriptor();
    let count = MAX_HISTORY_BYTES / MAX_POST_BYTES;
    row.text.clear();
    row.text = "x".repeat(MAX_HISTORY_BYTES / count - row.content_bytes());
    let history = |row: &ChannelMessage| {
        reply(ChannelResponse::History {
            supports_attachment_spans: false,
            messages: vec![row.clone(); count],
            next_before: None,
            next_after: None,
            cursor: cursor(count as u64),
        })
    };
    let mut codec = Codec::new();
    codec.encode_response(&history(&row)).unwrap();
    row.attachments[0]
        .file
        .as_mut()
        .unwrap()
        .host_path
        .push("longer");
    let error = codec
        .encode_response(&history(&row))
        .unwrap_err()
        .to_string();
    assert!(error.contains("channel history page exceeds byte limit"));

    let mut b = Builder::new();
    let id = b.create_string(row.message.id.as_ref());
    let author_id = b.create_string(row.message.author.id.as_ref());
    let author_name = b.create_string(&row.message.author.display_name);
    let author =
        g::ChannelParticipant::create(&mut b, author_id, g::ParticipantKind::User, author_name);
    let mention = b.create_string(row.message.mentions[0].as_ref());
    let mentions = b.create_vector([mention]);
    let reply_to = b.create_string(row.message.reply_to.as_ref().unwrap().as_ref());
    let attachment_id = b.create_string(row.message.attachments[0].as_ref());
    let attachment_ids = b.create_vector([attachment_id]);
    let summary = g::ChannelMessageSummary::create(
        &mut b,
        id,
        1u64,
        author,
        0u64,
        g::PostIntent::Note,
        mentions,
        Some(reply_to),
        attachment_ids,
        None::<Offset<[Offset<g::ChannelResolvedMentionSpan>]>>,
        None::<Offset<g::ChannelSource>>,
        None::<Offset<g::RoleAttribution>>,
        None::<Offset<g::ChannelParticipant>>,
        None::<Offset<g::ChannelEvent>>,
    );
    let descriptor = native_descriptor(&mut b, &row.attachments[0]);
    let attachments = b.create_vector([descriptor]);
    let text = b.create_string(&row.text);
    let alias = g::ChannelMessage::create(
        &mut b,
        summary,
        text,
        attachments,
        None::<Offset<str>>,
        None::<Offset<[Offset<g::ChannelAttachmentSpan>]>>,
        None::<g::HarnessKind>,
        None::<Offset<g::HarnessModel>>,
        None::<Offset<g::QuestionForm>>,
        None::<Offset<g::AnsweredQuestion>>,
    );
    let messages = b.create_vector(vec![alias; count].as_slice());
    let channel = b.create_string("channel");
    let cursor = g::ChannelCursor::create(&mut b, channel, count as u64);
    let response = g::ChannelResponseHistory::create(
        &mut b,
        messages,
        None::<Offset<g::OptionalU64>>,
        None::<Offset<g::OptionalU64>>,
        cursor,
        false,
    );
    let response = g::ChannelResponse::create_channel_response_history(&mut b, response);
    let error = decode_native_channel_response(&mut b, response).unwrap_err();
    assert!(error.contains("channel history page exceeds byte limit"));
}

#[test]
fn native_thumbnail_rejects_empty_and_oversized_vectors() {
    for size in [0, MAX_THUMBNAIL_BYTES + 1] {
        let mut b = Builder::new();
        let id = b.create_string("attachment");
        let bytes = b.create_vector(vec![0u8; size].as_slice());
        let response = g::ChannelResponseAttachmentThumbnail::create(&mut b, id, Some(bytes));
        let response =
            g::ChannelResponse::create_channel_response_attachment_thumbnail(&mut b, response);
        assert_eq!(response.tag(), 18);
        let error = decode_native_channel_response(&mut b, response).unwrap_err();
        assert!(error.contains("thumbnail size outside bounds"));
    }
}

fn decode_native_channel_response(
    b: &mut Builder,
    response: planus::UnionOffset<g::ChannelResponse>,
) -> Result<Response, String> {
    let payload = g::ChannelPayload::create(b, response);
    let payload = g::Payload::create_channel_payload(b, payload);
    assert_eq!(payload.tag(), 4);
    let payload = g::OptionalPayload::create(b, payload);
    let root = g::Response::create(
        b,
        PROTOCOL_VERSION,
        true,
        Some(payload),
        None::<Offset<str>>,
        None::<Offset<g::OptionalFailure>>,
    );
    decode_response(b.finish(root, None)).map_err(|error| error.to_string())
}

#[test]
fn native_history_budgets_source_ids_even_for_aliased_rows() {
    let count = MAX_HISTORY_BYTES / MAX_POST_BYTES;
    let mut message = ChannelMessage {
        attachment_spans: Vec::new(),
        message: MessageSummary {
            id: MessageId("test".into()),
            author: Participant {
                id: ParticipantId("test".into()),
                display_name: "test".into(),
                ..participant()
            },
            mentions: vec![],
            reply_to: None,
            attachments: vec![],
            ..message()
        },
        text: String::new(),
        attachments: vec![],
        current_delegation: None,
        author_harness: None,
        author_model: None,
        question_form: None,
        question_answer: None,
    };
    message.text = "x".repeat(MAX_HISTORY_BYTES / count - message.content_bytes());
    let history = |message: &ChannelMessage| {
        reply(ChannelResponse::History {
            supports_attachment_spans: false,
            messages: (1..=count)
                .map(|sequence| {
                    let mut message = message.clone();
                    message.message.sequence = sequence as u64;
                    message
                })
                .collect(),
            next_before: None,
            next_after: None,
            cursor: cursor(count as u64),
        })
    };
    let mut codec = Codec::new();
    codec.encode_response(&history(&message)).unwrap();
    message.message.source = Some(source());
    let response = history(&message);
    let error = codec.encode_response(&response).unwrap_err().to_string();
    assert!(error.contains("channel history page exceeds byte limit"));

    let mut b = Builder::new();
    let id = b.create_string("test");
    let author = g::ChannelParticipant::create(&mut b, id, g::ParticipantKind::User, id);
    let empty_ids = b.create_vector([] as [Offset<str>; 0]);
    let linked = message.message.source.as_ref().unwrap();
    let source_channel = b.create_string(linked.channel_id.as_ref());
    let source_message = b.create_string(linked.message_id.as_ref());
    let source = g::ChannelSource::create(&mut b, source_channel, source_message);
    let metadata = g::ChannelMessageSummary::create(
        &mut b,
        id,
        1u64,
        author,
        0u64,
        g::PostIntent::Note,
        empty_ids,
        None::<Offset<str>>,
        empty_ids,
        None::<Offset<[Offset<g::ChannelResolvedMentionSpan>]>>,
        Some(source),
        None::<Offset<g::RoleAttribution>>,
        None::<Offset<g::ChannelParticipant>>,
        None::<Offset<g::ChannelEvent>>,
    );
    let text = b.create_string(&message.text);
    let attachments = b.create_vector([] as [Offset<g::AttachmentDescriptor>; 0]);
    let alias = g::ChannelMessage::create(
        &mut b,
        metadata,
        text,
        attachments,
        None::<Offset<str>>,
        None::<Offset<[Offset<g::ChannelAttachmentSpan>]>>,
        None::<g::HarnessKind>,
        None::<Offset<g::HarnessModel>>,
        None::<Offset<g::QuestionForm>>,
        None::<Offset<g::AnsweredQuestion>>,
    );
    let messages = b.create_vector(vec![alias; count].as_slice());
    let cursor = g::ChannelCursor::create(&mut b, id, count as u64);
    let response = g::ChannelResponseHistory::create(
        &mut b,
        messages,
        None::<Offset<g::OptionalU64>>,
        None::<Offset<g::OptionalU64>>,
        cursor,
        false,
    );
    let response = g::ChannelResponse::create_channel_response_history(&mut b, response);
    let error = decode_native_channel_response(&mut b, response).unwrap_err();
    assert!(error.contains("channel history page exceeds byte limit"));
}

#[test]
fn native_subscription_requires_explicit_consistent_status() {
    use g::ChannelSubscriptionStatus::{Closed, Unspecified};

    for (status, more, expected_error) in [
        (Unspecified, false, "missing channel subscription status"),
        (
            Closed,
            true,
            "a closed subscription cannot have more changes",
        ),
    ] {
        let mut b = Builder::new();
        let channel = b.create_string("channel");
        let cursor = g::ChannelCursor::create(&mut b, channel, 0u64);
        let changes = b.create_vector([] as [Offset<g::ChannelChange>; 0]);
        let response = g::ChannelResponseChanges::create(&mut b, cursor, changes, more, status);
        let response = g::ChannelResponse::create_channel_response_changes(&mut b, response);
        let error = decode_native_channel_response(&mut b, response).unwrap_err();
        assert!(error.contains(expected_error));
    }
}

#[test]
fn attachment_json_uses_canonical_base64_in_both_directions() {
    let bytes = vec![0, 255, 128, 1];
    let request = ChannelRequest::UploadAttachment {
        channel_id: channel(),
        upload: AttachmentUpload {
            media_type: AttachmentMediaType::Png,
            alt_text: None,
            bytes: bytes.clone(),
        },
    };
    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json["upload"]["bytes"], "AP+AAQ==");
    assert_eq!(
        serde_json::from_value::<ChannelRequest>(json).unwrap(),
        request
    );

    let response = ChannelResponse::Attachment {
        attachment: AttachmentDescriptor {
            byte_len: 4,
            ..descriptor()
        },
        bytes: bytes::Bytes::from(bytes),
    };
    let json = serde_json::to_value(&response).unwrap();
    assert_eq!(json["bytes"], "AP+AAQ==");
    assert_eq!(
        serde_json::from_value::<ChannelResponse>(json).unwrap(),
        response
    );
}

#[test]
fn attachment_json_accepts_size_limit_and_rejects_malformed_or_oversized_input() {
    use base64::{Engine, engine::general_purpose::STANDARD};

    let bytes = vec![0xff; MAX_ATTACHMENT_BYTES];
    let upload = AttachmentUpload {
        media_type: AttachmentMediaType::Png,
        alt_text: None,
        bytes,
    };
    let json = serde_json::to_string(&upload).unwrap();
    assert_eq!(
        serde_json::from_str::<AttachmentUpload>(&json).unwrap(),
        upload
    );

    // The first oversized resource occupies the same number of encoded characters
    // as the largest legal one, so checking the Base64 string length alone is insufficient.
    let oversized = STANDARD.encode(vec![0xff; MAX_ATTACHMENT_BYTES + 1]);
    assert_eq!(oversized.len(), MAX_ATTACHMENT_BYTES.div_ceil(3) * 4);
    for invalid in [
        json!(oversized),
        json!([0, 255]),
        json!(""),
        json!("AP8"),
        json!("!!!!"),
    ] {
        assert!(
            serde_json::from_value::<AttachmentUpload>(json!({
                "media_type": "image/png", "bytes": &invalid
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ChannelResponse>(json!({
                "kind": "attachment", "attachment": descriptor(), "bytes": invalid
            }))
            .is_err()
        );
    }
}

#[test]
fn thumbnail_eligibility_is_limited_to_png_descriptors() {
    assert!(descriptor().may_have_thumbnail());
    let mut attachment = file_descriptor();
    for (name, mime_type, download_only, eligible) in [
        ("photo.png", "image/PnG", false, true),
        ("photo.png", "image/png", true, false),
        ("photo.jpg", "image/jpeg", false, false),
        ("photo.JPEG", "IMAGE/JPEG", false, false),
        ("photo.webp", "image/webp", false, false),
        ("photo.png", "application/octet-stream", false, false),
    ] {
        let file = attachment.file.as_mut().unwrap();
        file.display_name = name.into();
        file.mime_type = mime_type.into();
        file.download_only = download_only;
        assert_eq!(attachment.may_have_thumbnail(), eligible, "{name}");
    }
}

#[test]
fn thumbnail_json_is_optional_and_canonically_bounded() {
    use base64::{Engine, engine::general_purpose::STANDARD};

    for bytes in [None, Some(bytes::Bytes::from_static(&[0, 255, 128, 1]))] {
        let response = ChannelResponse::AttachmentThumbnail {
            attachment_id: attachment_id(),
            bytes,
        };
        let value = serde_json::to_value(&response).unwrap();
        if let ChannelResponse::AttachmentThumbnail { bytes: Some(_), .. } = &response {
            assert_eq!(value["bytes"], "AP+AAQ==");
        } else {
            assert!(value.get("bytes").is_none());
        }
        assert_eq!(
            serde_json::from_value::<ChannelResponse>(value).unwrap(),
            response
        );
    }

    let oversized = STANDARD.encode(vec![0; MAX_THUMBNAIL_BYTES + 1]);
    assert_eq!(oversized.len(), MAX_THUMBNAIL_BYTES.div_ceil(3) * 4);
    assert!(
        serde_json::from_value::<ChannelResponse>(json!({
            "kind": "attachment_thumbnail",
            "attachment_id": attachment_id(),
            "bytes": oversized,
        }))
        .is_err()
    );
}

fn resolved_span(start: u32, end: u32) -> ChannelResolvedMentionSpan {
    ChannelResolvedMentionSpan {
        start,
        end,
        participant: Participant {
            id: mention_binding().participant_id,
            kind: ParticipantKind::Agent,
            display_name: "Agent".into(),
        },
    }
}

#[test]
fn empty_mention_spans_preserve_legacy_json_and_retry_bytes() {
    let legacy = r#"{"idempotency_key":"same-request","text":"private @literal\nbody","intent":"report","mentions":["stable-agent"],"reply_to":"message","attachments":["attachment"]}"#;
    assert_eq!(serde_json::to_string(&post()).unwrap(), legacy);
    assert_eq!(serde_json::from_str::<ChannelPost>(legacy).unwrap(), post());

    let legacy = serde_json::to_value(message()).unwrap();
    assert!(legacy.get("mention_spans").is_none());
    assert!(legacy.get("coordinator_addressee").is_none());
    assert_eq!(
        serde_json::from_value::<MessageSummary>(legacy).unwrap(),
        message()
    );
}

fn test_model() -> std::sync::Arc<crate::HarnessModel> {
    crate::HarnessModel {
        kind: crate::HarnessModelKind::LastUsed,
        id: "model-id".into(),
        provider: Some("provider".into()),
        label: Some("Model".into()),
    }
    .into()
}

#[test]
fn channel_harness_attribution_distinguishes_claude_from_absence_and_refuses_user_claims() {
    let mut message = renderable_message();
    message.message.author.kind = ParticipantKind::Agent;
    let mut codec = Codec::new();
    for harness in [
        None,
        Some(crate::HarnessKind::Claude),
        Some(crate::HarnessKind::Omp),
    ] {
        message.author_harness = harness;
        message.author_model = harness.map(|_| test_model());
        let response = reply(ChannelResponse::Message {
            message: Box::new(message.clone()),
        });
        let encoded = codec.encode_response(&response).unwrap();
        let decoded = decode_response(encoded).unwrap();
        assert_eq!(decoded.version, PROTOCOL_VERSION);
        assert!(
            matches!(decoded.result, Some(Payload::Channels(ChannelResponse::Message {
                message: actual
            })) if *actual == message)
        );
    }

    message.message.author.kind = ParticipantKind::User;
    let response = reply(ChannelResponse::Message {
        message: Box::new(message),
    });
    let error = codec.encode_response(&response).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("only agent posts can carry harness attribution")
    );
}

#[test]
fn coordinator_addressee_round_trips_as_bounded_display_metadata() {
    let mut message = renderable_message();
    let before = message.content_bytes();
    let holder = Participant {
        id: message.message.mentions[0].clone(),
        kind: ParticipantKind::Agent,
        display_name: "Stéphanie".into(),
    };
    let snapshot_bytes = holder.id.as_ref().len() + holder.display_name.len();
    message.message.coordinator_addressee = Some(holder);
    assert_eq!(message.content_bytes() - before, snapshot_bytes);

    let json = serde_json::to_value(&message.message).unwrap();
    assert_eq!(
        json["coordinator_addressee"],
        json!({"id":"stable-agent","kind":"agent","display_name":"Stéphanie"})
    );
    assert_eq!(
        serde_json::from_value::<MessageSummary>(json).unwrap(),
        message.message
    );

    let mut codec = Codec::new();
    let response = reply(ChannelResponse::Message {
        message: Box::new(message.clone()),
    });
    let encoded = codec.encode_response(&response).unwrap();
    let decoded = decode_response(encoded).unwrap();
    assert!(
        matches!(decoded.result, Some(Payload::Channels(ChannelResponse::Message { message: actual })) if *actual == message)
    );

    message.message.mentions.clear();
    let invalid = reply(ChannelResponse::Message {
        message: Box::new(message),
    });
    assert!(
        codec
            .encode_response(&invalid)
            .unwrap_err()
            .to_string()
            .contains("coordinator addressee must be an addressed agent")
    );
}

#[test]
fn native_receipt_rejects_an_addressed_user_as_coordinator() {
    let mut b = Builder::new();
    let user_id = b.create_string("user");
    let name = b.create_string("User");
    let user = g::ChannelParticipant::create(&mut b, user_id, g::ParticipantKind::User, name);
    let mentions = b.create_vector([user_id]);
    let id = b.create_string("message");
    let attachments = b.create_vector([] as [Offset<str>; 0]);
    let summary = g::ChannelMessageSummary::create(
        &mut b,
        id,
        1u64,
        user,
        0u64,
        g::PostIntent::Note,
        mentions,
        None::<Offset<str>>,
        attachments,
        None::<Offset<[Offset<g::ChannelResolvedMentionSpan>]>>,
        None::<Offset<g::ChannelSource>>,
        None::<Offset<g::RoleAttribution>>,
        Some(user),
        None::<Offset<g::ChannelEvent>>,
    );
    let receipt = g::ChannelResponsePosted::create(
        &mut b,
        summary,
        0u32,
        false,
        None::<Offset<str>>,
        None::<Offset<g::ChannelReplyAck>>,
    );
    let response = g::ChannelResponse::create_channel_response_posted(&mut b, receipt);
    let error = decode_native_channel_response(&mut b, response).unwrap_err();
    assert!(
        error.contains("coordinator addressee must be an addressed agent"),
        "{error}"
    );
}

#[test]
fn native_post_rejects_malformed_mention_spans() {
    for (intervals, expected_error) in [
        (
            vec![(0u32, 0u32, "agent")],
            "invalid channel mention span interval",
        ),
        (vec![(1, 2, "agent")], "splits a UTF-8 character"),
        (vec![(0, 4, "agent")], "outside the body"),
        (
            vec![(0, 3, "agent"), (2, 3, "agent")],
            "invalid channel mention span interval",
        ),
        (
            vec![(2, 3, "agent"), (0, 2, "agent")],
            "invalid channel mention span interval",
        ),
        (
            vec![(0, 2, "other")],
            "does not reference an addressed participant",
        ),
        (
            vec![(0, 2, "agent"); MAX_MENTIONS + 1],
            "channel vector exceeds limit",
        ),
    ] {
        let mut b = Builder::new();
        let channel = b.create_string("channel");
        let key = b.create_string("key");
        let text = b.create_string("é!");
        let agent = b.create_string("agent");
        let mentions = b.create_vector([agent]);
        let attachments = b.create_vector([] as [Offset<str>; 0]);
        let spans: Vec<_> = intervals
            .into_iter()
            .map(|(start, end, id)| {
                let id = b.create_string(id);
                g::ChannelMentionSpan::create(&mut b, start, end, id)
            })
            .collect();
        let spans = b.create_vector(spans.as_slice());
        let post = g::ChannelPost::create(
            &mut b,
            key,
            text,
            g::PostIntent::Note,
            mentions,
            None::<Offset<str>>,
            attachments,
            Some(spans),
            None::<Offset<g::ChannelSource>>,
            false,
            None::<Offset<[Offset<g::ChannelAttachmentSpan>]>>,
            None::<Offset<[Offset<g::Question>]>>,
        );
        let request = g::ChannelRequestPost::create(&mut b, channel, post);
        let request = g::ChannelRequest::create_channel_request_post(&mut b, request);
        let channels = g::OperationChannels::create(&mut b, request, false, false);
        let operation = g::Operation::create_operation_channels(&mut b, channels);
        let root = g::Request::create(&mut b, PROTOCOL_VERSION, operation, false, false, false);
        let error = decode_request(b.finish(root, None))
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected_error), "{error}");
    }
}

#[test]
fn native_summary_checks_spans_against_body_only_when_present() {
    for (text, start, end, resolved_id, expected_error) in [
        (None, 1u32, 2, "agent", None),
        (Some("é"), 0, 2, "agent", None),
        (Some("é"), 1, 2, "agent", Some("splits a UTF-8 character")),
        (Some("é"), 0, 3, "agent", Some("outside the body")),
        (
            None,
            0,
            MAX_POST_BYTES as u32 + 1,
            "agent",
            Some("invalid channel mention span interval"),
        ),
        (
            None,
            0,
            2,
            "other",
            Some("does not reference an addressed participant"),
        ),
    ] {
        let mut b = Builder::new();
        let id = b.create_string("message");
        let agent = b.create_string("agent");
        let mentions = b.create_vector([agent]);
        let participant_id = b.create_string(resolved_id);
        let name = b.create_string("Agent");
        let participant =
            g::ChannelParticipant::create(&mut b, participant_id, g::ParticipantKind::Agent, name);
        let span = g::ChannelResolvedMentionSpan::create(&mut b, start, end, participant);
        let spans = b.create_vector([span]);
        let empty_ids = b.create_vector([] as [Offset<str>; 0]);
        let metadata = g::ChannelMessageSummary::create(
            &mut b,
            id,
            1u64,
            participant,
            0u64,
            g::PostIntent::Note,
            mentions,
            None::<Offset<str>>,
            empty_ids,
            Some(spans),
            None::<Offset<g::ChannelSource>>,
            None::<Offset<g::RoleAttribution>>,
            None::<Offset<g::ChannelParticipant>>,
            None::<Offset<g::ChannelEvent>>,
        );
        let response = if let Some(text) = text {
            let text = b.create_string(text);
            let attachments = b.create_vector([] as [Offset<g::AttachmentDescriptor>; 0]);
            let message = g::ChannelMessage::create(
                &mut b,
                metadata,
                text,
                attachments,
                None::<Offset<str>>,
                None::<Offset<[Offset<g::ChannelAttachmentSpan>]>>,
                None::<g::HarnessKind>,
                None::<Offset<g::HarnessModel>>,
                None::<Offset<g::QuestionForm>>,
                None::<Offset<g::AnsweredQuestion>>,
            );
            let response = g::ChannelResponseMessage::create(&mut b, message);
            g::ChannelResponse::create_channel_response_message(&mut b, response)
        } else {
            let response = g::ChannelResponsePosted::create(
                &mut b,
                metadata,
                0u32,
                false,
                None::<Offset<str>>,
                None::<Offset<g::ChannelReplyAck>>,
            );
            g::ChannelResponse::create_channel_response_posted(&mut b, response)
        };
        let result = decode_native_channel_response(&mut b, response);
        if let Some(expected_error) = expected_error {
            let error = result.unwrap_err();
            assert!(error.contains(expected_error), "{error}");
        } else {
            result.unwrap();
        }
    }
}

#[test]
fn native_history_validates_and_charges_resolved_spans_on_encode() {
    let mut message = renderable_message();
    message.text = "é".into();
    let mut codec = Codec::new();
    message.message.mention_spans.push(resolved_span(1, 2));
    let response = reply(ChannelResponse::History {
        supports_attachment_spans: false,
        messages: vec![message.clone()],
        next_before: None,
        next_after: None,
        cursor: cursor(9),
    });
    let error = codec.encode_response(&response).unwrap_err().to_string();
    assert!(error.contains("splits a UTF-8 character"));

    message.message.mention_spans.clear();
    message.text = "x".repeat(MAX_MENTIONS);
    let before = message.content_bytes();
    message.message.mention_spans = (0..MAX_MENTIONS as u32)
        .map(|start| {
            let mut span = resolved_span(start, start + 1);
            span.participant.display_name = "x".repeat(MAX_NAME_BYTES);
            span
        })
        .collect();
    let span = &message.message.mention_spans[0];
    let span_bytes = 2 * size_of::<u32>()
        + span.participant.display_name.len()
        + span.participant.id.as_ref().len();
    assert_eq!(message.content_bytes() - before, MAX_MENTIONS * span_bytes);
    let count = MAX_HISTORY_BYTES / message.content_bytes() + 1;
    assert!(count <= usize::from(MAX_PAGE_LIMIT));
    let response = reply(ChannelResponse::History {
        supports_attachment_spans: false,
        messages: vec![message; count],
        next_before: None,
        next_after: None,
        cursor: cursor(9),
    });
    let error = codec.encode_response(&response).unwrap_err().to_string();
    assert!(error.contains("channel history page exceeds byte limit"));
}

fn event_message() -> ChannelMessage {
    let mut message = renderable_message();
    message.message.author.kind = ParticipantKind::System;
    message.message.role = None;
    message.message.coordinator_addressee = None;
    message.message.event = Some(Box::new(ChannelEvent {
        kind: "future.kind".into(),
        id: "future.kind:example.test/owner/repo#1".into(),
        url: Some("https://example.test/owner/repo/pull/1".into()),
    }));
    message
}

#[test]
fn backend_events_round_trip_with_kinds_unknown_to_the_reader() {
    let mut message = event_message();
    let charged = message.content_bytes();
    let mut codec = Codec::new();
    let response = reply(ChannelResponse::Message {
        message: Box::new(message.clone()),
    });
    let decoded = decode_response(codec.encode_response(&response).unwrap()).unwrap();
    assert!(
        matches!(decoded.result, Some(Payload::Channels(ChannelResponse::Message { message: actual })) if *actual == message)
    );
    let event = message.message.event.take().unwrap();
    assert_eq!(
        charged - message.content_bytes(),
        event.kind.len() + event.id.len() + event.url.unwrap().len()
    );
}

#[test]
fn event_identity_and_backend_author_cannot_appear_apart() {
    let mut agent_claiming_event = event_message();
    agent_claiming_event.message.author.kind = ParticipantKind::Agent;
    let mut backend_without_event = event_message();
    backend_without_event.message.event = None;
    let mut unsafe_url = event_message();
    unsafe_url.message.event.as_mut().unwrap().url = Some("javascript:alert(1)".into());
    for message in [agent_claiming_event, backend_without_event, unsafe_url] {
        let response = reply(ChannelResponse::Message {
            message: Box::new(message),
        });
        assert!(Codec::new().encode_response(&response).is_err());
    }
}

#[test]
fn stored_events_source_stays_readable_but_new_posts_need_an_exact_channel() {
    let source = Some(Box::new(ChannelSource {
        channel_id: ChannelId("#events".into()),
        message_id: MessageId("message".into()),
    }));
    assert!(
        ChannelRequest::Post {
            channel_id: channel(),
            post: ChannelPost {
                source: source.clone(),
                ..post()
            },
        }
        .validate()
        .is_err()
    );
    let mut message = renderable_message();
    message.message.source = source;
    let mut codec = Codec::new();
    let response = reply(ChannelResponse::Message {
        message: Box::new(message.clone()),
    });
    let decoded = decode_response(codec.encode_response(&response).unwrap()).unwrap();
    assert!(
        matches!(decoded.result, Some(Payload::Channels(ChannelResponse::Message { message: actual })) if *actual == message)
    );
}

fn questions() -> Vec<Question> {
    serde_json::from_value(json!([
        {"id": "place", "ask": "Where?", "kind": "one", "other": false,
            "options": [{"label": "Above", "detail": "Close"}, {"label": "Below"}]},
        {"id": "note", "ask": "Why?", "kind": "text", "optional": true}
    ]))
    .unwrap()
}

fn answers() -> QuestionAnswers {
    serde_json::from_value(json!({
        "place": {"selected": ["Above"]}, "note": {"text": "two\nlines"}
    }))
    .unwrap()
}

fn question_post() -> ChannelPost {
    ChannelPost {
        intent: PostIntent::Question,
        questions: questions(),
        ..post()
    }
}

fn asker() -> Participant {
    Participant {
        id: ParticipantId("stable-agent".into()),
        kind: ParticipantKind::Agent,
        display_name: "Mira".into(),
    }
}

fn question_states() -> [QuestionState; 4] {
    [
        QuestionState::Open,
        QuestionState::Answered {
            answer_id: MessageId("answer".into()),
            at_ms: 88,
            answers: answers(),
        },
        QuestionState::Dismissed { at_ms: 89 },
        QuestionState::Withdrawn {
            at_ms: 90,
            reason: Some("Answered by email".into()),
        },
    ]
}

fn question_message(state: QuestionState) -> ChannelMessage {
    let (text, fallback_start) = Question::append_markdown(&questions(), "Détails").unwrap();
    ChannelMessage {
        message: MessageSummary {
            author: asker(),
            mentions: Vec::new(),
            ..message()
        },
        text,
        question_form: Some(Box::new(QuestionForm {
            questions: questions(),
            fallback_start,
            state,
            revision: 12,
            author_departed: true,
        })),
        ..renderable_message()
    }
}

fn answer_message() -> ChannelMessage {
    ChannelMessage {
        question_answer: Some(Box::new(AnsweredQuestion {
            question: MessageId("previous".into()),
            question_sequence: 3,
            asker: asker(),
            answers: answers(),
        })),
        ..renderable_message()
    }
}

fn round_trip_response(response: ChannelResponse) {
    let response = reply(response);
    let mut codec = Codec::new();
    let payload = codec.encode_response(&response).unwrap();
    let (Some(Payload::Channels(decoded)), Some(Payload::Channels(expected))) =
        (decode_response(payload).unwrap().result, response.result)
    else {
        panic!("expected channel responses")
    };
    assert_eq!(decoded, expected);
    let json = serde_json::to_value(&expected).unwrap();
    assert_eq!(
        serde_json::from_value::<ChannelResponse>(json).unwrap(),
        expected
    );
}

#[test]
fn posts_with_questions_are_refused_by_older_daemons() {
    for (post, questions) in [(post(), false), (question_post(), true)] {
        let request = Request::new(Operation::Channels {
            request: ChannelRequest::Post {
                channel_id: channel(),
                post: post.clone(),
            },
        });
        let mut codec = Codec::new();
        let payload = codec.encode_request(&request).unwrap();
        let frame = encode_frame(Kind::Request, payload).unwrap();
        let header = &frame[..HEADER_LEN];
        assert!(framing::frame_payload_len(header, Kind::Request, MAX_REQUEST).is_ok());
        assert_eq!(
            framing::frame_payload_len_with_capabilities(
                header,
                Kind::Request,
                MAX_REQUEST,
                SUPPORTED_CAPABILITIES,
            )
            .is_err(),
            questions
        );
        let Operation::Channels {
            request: ChannelRequest::Post { post: decoded, .. },
        } = decode_request(payload).unwrap().operation
        else {
            panic!("expected post")
        };
        assert_eq!(decoded, post);
        let json = serde_json::to_value(&post).unwrap();
        assert_eq!(json.get("questions").is_some(), questions);
        assert_eq!(serde_json::from_value::<ChannelPost>(json).unwrap(), post);
    }
}

#[test]
fn only_a_question_from_an_agent_to_a_shared_channel_can_carry_a_form() {
    ChannelPost {
        text: String::new(),
        attachments: Vec::new(),
        ..question_post()
    }
    .validate()
    .unwrap();
    for intent in [PostIntent::Note, PostIntent::Report] {
        assert!(
            ChannelPost {
                intent,
                ..question_post()
            }
            .validate()
            .is_err()
        );
    }
    let fits = "x".repeat(MAX_POST_BYTES);
    assert!(
        ChannelPost {
            text: fits,
            ..question_post()
        }
        .validate()
        .is_err()
    );
    let mut codec = Codec::new();
    for operation in [
        Operation::Channels {
            request: ChannelRequest::PostUser {
                channel_id: channel(),
                post: question_post(),
                bindings: vec![mention_binding()],
            },
        },
        Operation::Agent {
            launch_id: "caller".into(),
            token: "secret".into(),
            guard: None,
            request: crate::AgentRequest::ChannelDirectPost {
                launch_id: "peer".into(),
                post: Box::new(question_post()),
            },
        },
    ] {
        assert!(codec.encode_request(&Request::new(operation)).is_err());
    }
}

#[test]
fn question_actions_round_trip_as_mutations() {
    for action in [
        QuestionAction::Answer { answers: answers() },
        QuestionAction::Dismiss {},
        QuestionAction::Withdraw {
            reason: Some("Not needed".into()),
        },
        QuestionAction::Withdraw { reason: None },
    ] {
        let request = ChannelRequest::ResolveQuestion {
            channel_id: channel(),
            message_id: message_id(),
            idempotency_key: "attempt".into(),
            action,
        };
        assert!(!request.is_observational());
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(
            serde_json::from_value::<ChannelRequest>(json).unwrap(),
            request
        );
        let mut codec = Codec::new();
        let payload = codec
            .encode_request(&Request::new(Operation::Channels {
                request: request.clone(),
            }))
            .unwrap();
        let Operation::Channels { request: decoded } = decode_request(payload).unwrap().operation
        else {
            panic!("expected channel request")
        };
        assert_eq!(decoded, request);
    }
}

#[test]
fn question_state_round_trips_on_messages_and_receipts() {
    for state in question_states() {
        round_trip_response(ChannelResponse::Message {
            message: Box::new(question_message(state.clone())),
        });
        round_trip_response(ChannelResponse::QuestionResolved {
            receipt: QuestionReceipt {
                channel_id: channel(),
                message_id: message_id(),
                accepted: false,
                state,
                revision: 12,
                author_departed: true,
                wake_count: 0,
            },
        });
    }
    round_trip_response(ChannelResponse::Message {
        message: Box::new(answer_message()),
    });
}

#[test]
fn forms_and_answers_cannot_be_claimed_by_other_posts() {
    let mut user_form = question_message(QuestionState::Open);
    user_form.message.author = participant();
    let mut split_character = question_message(QuestionState::Open);
    split_character
        .question_form
        .as_mut()
        .unwrap()
        .fallback_start = 2;
    let mut no_fallback = question_message(QuestionState::Open);
    no_fallback.question_form.as_mut().unwrap().fallback_start = no_fallback.text.len() as u32;
    let mut agent_answer = answer_message();
    agent_answer.message.author = asker();
    let mut other_target = answer_message();
    other_target.message.reply_to = Some(MessageId("elsewhere".into()));
    for message in [
        user_form,
        split_character,
        no_fallback,
        agent_answer,
        other_target,
    ] {
        let response = reply(ChannelResponse::Message {
            message: Box::new(message),
        });
        assert!(Codec::new().encode_response(&response).is_err());
    }
}

#[test]
fn question_receipts_cannot_contradict_their_state() {
    let receipt = |accepted, state, wake_count| {
        reply(ChannelResponse::QuestionResolved {
            receipt: QuestionReceipt {
                channel_id: channel(),
                message_id: message_id(),
                accepted,
                state,
                revision: 1,
                author_departed: false,
                wake_count,
            },
        })
    };
    let mut codec = Codec::new();
    let dismissed = QuestionState::Dismissed { at_ms: 1 };
    assert!(
        codec
            .encode_response(&receipt(true, dismissed.clone(), 1))
            .is_ok()
    );
    assert!(
        codec
            .encode_response(&receipt(false, dismissed, 1))
            .is_err()
    );
    assert!(
        codec
            .encode_response(&receipt(true, QuestionState::Open, 0))
            .is_err()
    );
}

#[test]
fn channel_summary_reports_open_questions_apart_from_unread_attention() {
    let summary = ChannelSummary {
        read_through: 9,
        unread_attention: false,
        unread_attention_count: 0,
        open_questions: Some(OpenQuestions {
            count: 2,
            oldest: message_id(),
            oldest_sequence: 4,
            needs_attention: true,
        }),
        question_change: 31,
        ..summary()
    };
    round_trip_response(ChannelResponse::Channel {
        channel: summary.clone(),
    });
    let json = serde_json::to_value(ChannelSummary {
        open_questions: None,
        question_change: 0,
        ..summary
    })
    .unwrap();
    assert!(json.get("open_questions").is_none() && json.get("question_change").is_none());
}

#[test]
fn question_changes_identify_their_message() {
    let changes = |kind, message_id| ChannelResponse::Changes {
        cursor: cursor(8),
        changes: vec![ChannelChange {
            sequence: 8,
            kind,
            message_id,
        }],
        more: false,
        status: ChannelSubscriptionStatus::Active,
    };
    round_trip_response(changes(ChannelChangeKind::Question, Some(message_id())));
    for invalid in [
        changes(ChannelChangeKind::Question, None),
        changes(ChannelChangeKind::Post, Some(message_id())),
    ] {
        assert!(Codec::new().encode_response(&reply(invalid)).is_err());
    }
}

#[test]
fn native_answers_reject_a_question_answered_twice() {
    let mut b = Builder::new();
    let answer = |b: &mut Builder| {
        let id = b.create_string("place");
        let text = b.create_string("text");
        g::QuestionAnswer::create(
            b,
            id,
            None::<Offset<[Offset<str>]>>,
            None::<Offset<str>>,
            text,
        )
    };
    let answers = [answer(&mut b), answer(&mut b)];
    let answers = b.create_vector(answers.as_slice());
    let action = g::QuestionActionAnswer::create(&mut b, answers);
    let action = g::QuestionAction::create_question_action_answer(&mut b, action);
    let channel = b.create_string("channel");
    let message = b.create_string("message");
    let key = b.create_string("key");
    let resolve = g::ChannelRequestResolveQuestion::create(&mut b, channel, message, key, action);
    let request = g::ChannelRequest::create_channel_request_resolve_question(&mut b, resolve);
    let channels = g::OperationChannels::create(&mut b, request, false, false);
    let operation = g::Operation::create_operation_channels(&mut b, channels);
    let root = g::Request::create(&mut b, PROTOCOL_VERSION, operation, false, false, false);
    let error = decode_request(b.finish(root, None))
        .unwrap_err()
        .to_string();
    assert!(error.contains("duplicate answer"), "{error}");
}
