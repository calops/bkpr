use super::*;
use crate::*;
use std::io::Cursor;

fn assert_request(operation: Operation) {
    let original = Request::new(operation);
    let mut codec = Codec::new();
    let decoded = decode_request(codec.encode_request(&original).unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(&original).unwrap(),
        serde_json::to_value(&decoded).unwrap()
    );
}

#[test]
fn usage_window_timestamp_accepts_the_pre_timestamp_native_representation() {
    use crate::usage::UsageObservation;
    let request = decode_request(include_bytes!(
        "fixtures/usage-window-pre-observation-time.bin"
    ))
    .unwrap();
    let Operation::HarnessUsage { report, .. } = request.operation else {
        panic!("expected usage report");
    };
    let UsageObservation::Available {
        source_at_ms,
        windows,
    } = &report.accounts[0].observation
    else {
        panic!("expected allowance");
    };
    assert_eq!(*source_at_ms, Some(55));
    assert_eq!(report.accounts[0].observed_at_ms, 77);
    assert_eq!(windows[0].used, Some(0.34));
    assert_eq!(windows[0].observed_at_ms, None);
    let encoded = serde_json::to_value(&windows[0]).unwrap();
    assert!(encoded.get("observed_at_ms").is_none());
    let restored: crate::usage::UsageWindow = serde_json::from_value(encoded).unwrap();
    assert_eq!(restored.observed_at_ms, None);
    assert_request(Operation::HarnessUsage {
        launch_id: "fixture".into(),
        token: "fixture-capability".into(),
        report,
    });
}

#[test]
fn usage_report_preserves_all_windows_unknown_accounts_and_selection() {
    use crate::usage::*;
    assert_request(Operation::Usage {
        after: Some(UsageCursor {
            instance_id: "session-incarnation".into(),
            revision: 42,
        }),
        wait_ms: MAX_WAIT_MS,
        curated: true,
    });
    let mut report = UsageReport {
        sequence: 17,
        accounts: vec![AccountUsage {
            account: UsageAccount {
                provider_id: "provider".into(),
                provider_name: "Provider".into(),
                account_id: None,
                account_label: None,
                local_id: Some("credential-one".into()),
            },
            observed_at_ms: 123,
            observation: UsageObservation::Available {
                source_at_ms: None,
                windows: vec![
                    UsageWindow {
                        id: "five-hour".into(),
                        label: "Five hours".into(),
                        unit: UsageUnit::Fraction {},
                        used: Some(0.7),
                        remaining: None,
                        limit: None,
                        resets_at_ms: Some(555),
                        duration_seconds: Some(18000),
                        notes: vec!["Model: fable".into(), "Shared with organization".into()],
                        limited: Some(true),
                        next_expiry_at_ms: None,
                        observed_at_ms: Some(110),
                    },
                    UsageWindow {
                        id: "credits".into(),
                        label: "Credits".into(),
                        unit: UsageUnit::Currency { code: "USD".into() },
                        used: None,
                        remaining: Some(2.5),
                        limit: Some(10.0),
                        resets_at_ms: None,
                        duration_seconds: None,
                        notes: vec!["Combined budget".into()],
                        limited: None,
                        next_expiry_at_ms: None,
                        observed_at_ms: Some(0),
                    },
                    UsageWindow {
                        id: "model".into(),
                        label: "Model requests".into(),
                        unit: UsageUnit::Requests {},
                        used: None,
                        remaining: None,
                        limit: Some(5.0),
                        resets_at_ms: None,
                        duration_seconds: None,
                        notes: vec![],
                        limited: Some(false),
                        next_expiry_at_ms: None,
                        observed_at_ms: None,
                    },
                    UsageWindow {
                        id: "banked".into(),
                        label: "Banked resets".into(),
                        unit: UsageUnit::Resets {},
                        used: None,
                        remaining: Some(2.0),
                        limit: None,
                        resets_at_ms: None,
                        duration_seconds: None,
                        notes: vec!["Redemption cooldown: 30 minutes".into()],
                        limited: None,
                        next_expiry_at_ms: Some(777),
                        observed_at_ms: None,
                    },
                ],
            },
        }],
        active: vec![UsageSelection {
            provider_id: "provider".into(),
            account_id: None,
            local_id: Some("credential-one".into()),
        }],
        version_requirement: Some(UsageVersionRequirement {
            actual_version: Some("18.19.0".into()),
            minimum_version: "19.4.0".into(),
        }),
    };
    assert_request(Operation::HarnessUsage {
        launch_id: "launch".into(),
        token: "secret".into(),
        report: report.clone(),
    });
    let mut second = report.accounts[0].clone();
    second.account.local_id = Some("credential-two".into());
    assert_ne!(
        report.accounts[0].account.key("launch"),
        second.account.key("launch")
    );
    assert_ne!(
        second.account.key("launch"),
        second.account.key("another-launch")
    );
    let mut known = second.account.clone();
    known.account_id = Some("actual-account".into());
    let mut same_known = known.clone();
    same_known.local_id = Some("another-credential".into());
    assert_eq!(known.key("launch"), same_known.key("another-launch"));
    assert_eq!(
        report.active[0].key("launch"),
        report.accounts[0].account.key("launch")
    );
    report.accounts.push(second);
    report.version_requirement.as_mut().unwrap().actual_version = None;
    assert_request(Operation::HarnessUsage {
        launch_id: "launch".into(),
        token: "secret".into(),
        report: report.clone(),
    });
    let mut invalid_version = report.clone();
    invalid_version
        .version_requirement
        .as_mut()
        .unwrap()
        .minimum_version
        .push('\n');
    assert!(invalid_version.validate().is_err());
    report.version_requirement = None;
    assert_request(Operation::HarnessUsage {
        launch_id: "launch".into(),
        token: "secret".into(),
        report: report.clone(),
    });
    let mut invalid = report;
    if let UsageObservation::Available { windows, .. } = &mut invalid.accounts[0].observation {
        windows[0].used = Some(f64::NAN);
    }
    let mut codec = Codec::new();
    assert!(
        codec
            .encode_request(&Request::new(Operation::HarnessUsage {
                launch_id: "launch".into(),
                token: "secret".into(),
                report: invalid
            }))
            .is_err()
    );
}

#[test]
fn outer_request_debug_never_serializes_push_capabilities_or_proofs() {
    for request in [
        PushRequest::Enroll {
            request_id: "enroll".into(),
            subscription: PushSubscription {
                endpoint: "https://private-provider.test/capability-secret".into(),
                p256dh: "recipient-key-secret".into(),
                auth: "authentication-secret".into(),
            },
            policy: PushEndpointPolicy::default(),
            scope: NotificationScope::default(),
            kinds: vec![],
            replaces: None,
            device_label: None,
        },
        PushRequest::Confirm {
            destination_id: "destination".into(),
            generation: 1,
            nonce: "challenge-proof-secret".into(),
        },
    ] {
        let operation = Operation::Notifications {
            request: NotificationRequest::Push {
                request: Box::new(request),
            },
        };
        for operation in [
            operation.clone(),
            Operation::Client {
                authority: ClientAuthority {
                    client_id: "client".into(),
                    token: "attachment-secret".into(),
                },
                request: Box::new(operation),
            },
        ] {
            let debug = format!("{:?}", Request::new(operation));
            for secret in [
                "private-provider",
                "capability-secret",
                "recipient-key-secret",
                "authentication-secret",
                "challenge-proof-secret",
                "attachment-secret",
            ] {
                assert!(!debug.contains(secret));
            }
        }
    }
}

#[test]
fn push_requests_are_structural_and_reject_invalid_revisions() {
    let subscription = PushSubscription {
        endpoint: "https://push.example.test/private-capability".into(),
        p256dh: "recipient-key".into(),
        auth: "recipient-secret".into(),
    };
    let requests = [
        PushRequest::PublicKey {},
        PushRequest::List {
            supports_all_idle: false,
        },
        PushRequest::List {
            supports_all_idle: true,
        },
        PushRequest::Diagnostics {},
        PushRequest::Enroll {
            request_id: "enroll".into(),
            subscription,
            policy: PushEndpointPolicy {
                allow_private_cidrs: vec!["127.0.0.1/32".into()],
            },
            scope: NotificationScope {
                session_id: Some("session".into()),
                workspace_id: None,
                pane_id: None,
            },
            kinds: vec![NotificationKind::Attention, NotificationKind::Done],
            replaces: Some(PushRevision {
                destination_id: "destination".into(),
                generation: 7,
            }),
            device_label: Some("fixture phone".into()),
        },
        PushRequest::Confirm {
            destination_id: "destination".into(),
            generation: 8,
            nonce: "challenge-secret".into(),
        },
        PushRequest::Revoke {
            destination_id: "destination".into(),
            generation: 8,
        },
        PushRequest::Test {
            request_id: "test".into(),
            destination_id: "destination".into(),
            generation: 8,
        },
        PushRequest::Update {
            request_id: "update".into(),
            destination_id: "destination".into(),
            generation: 8,
            scope: NotificationScope::default(),
            kinds: vec![NotificationKind::Error],
        },
    ];
    for request in requests {
        if let PushRequest::Enroll { device_label, .. } = &request {
            assert!(device_label.is_some());
            let mut absent = request.clone();
            if let PushRequest::Enroll { device_label, .. } = &mut absent {
                *device_label = None;
            }
            assert_request(Operation::Notifications {
                request: NotificationRequest::Push {
                    request: Box::new(absent),
                },
            });
        }
        assert!(!format!("{request:?}").contains("secret"));
        assert_request(Operation::Notifications {
            request: NotificationRequest::Push {
                request: Box::new(request),
            },
        });
    }
    let request = Request::new(Operation::Notifications {
        request: NotificationRequest::Push {
            request: Box::new(PushRequest::Confirm {
                destination_id: "destination".into(),
                generation: 0,
                nonce: "proof".into(),
            }),
        },
    });
    assert!(Codec::new().encode_request(&request).is_err());
    let mut builder = Builder::new();
    let id = builder.create_string("destination");
    let proof = builder.create_string("proof");
    let confirm = g::PushRequestConfirm::create(&mut builder, id, 0, proof);
    let push = g::PushRequest::create_push_request_confirm(&mut builder, confirm);
    let request = g::NotificationRequestPush::create(&mut builder, push);
    let request = g::NotificationRequest::create_notification_request_push(&mut builder, request);
    let operation = g::OperationNotifications::create(&mut builder, request);
    let operation = g::Operation::create_operation_notifications(&mut builder, operation);
    let request = g::Request::create(
        &mut builder,
        PROTOCOL_VERSION,
        operation,
        false,
        false,
        false,
    );
    let bytes = builder.finish(request, None).to_vec();
    assert!(decode_request(&bytes).is_err());
}

#[test]
fn notifications_roundtrip_structural_requests_and_optional_cursors() {
    let kinds = vec![
        NotificationKind::Attention,
        NotificationKind::Error,
        NotificationKind::Idle,
        NotificationKind::Done,
        NotificationKind::AllIdle,
    ];
    for scope in [
        NotificationScope::default(),
        NotificationScope {
            session_id: Some("session".into()),
            workspace_id: Some("workspace".into()),
            pane_id: Some("pane".into()),
        },
    ] {
        for after in [
            None,
            Some(NotificationCursor {
                store_id: "store".into(),
                sequence: 0,
                loss_generation: 0,
            }),
            Some(NotificationCursor {
                store_id: "store".into(),
                sequence: u64::MAX,
                loss_generation: u64::MAX,
            }),
            Some(NotificationCursor {
                store_id: "store".into(),
                sequence: 7,
                loss_generation: 3,
            }),
        ] {
            for enabled in [Vec::new(), kinds.clone()] {
                for (
                    limit,
                    include_channel_attention,
                    include_session_aggregates,
                    supports_channel_notes,
                ) in [
                    (1, true, false, false),
                    (MAX_NOTIFICATION_LIMIT, false, true, false),
                    (1, false, false, true),
                    (MAX_NOTIFICATION_LIMIT, true, true, true),
                ] {
                    let query = NotificationQuery {
                        scope: scope.clone(),
                        kinds: enabled.clone(),
                        limit,
                        include_channel_attention,
                        include_session_aggregates,
                        supports_channel_notes,
                    };
                    assert_request(Operation::Notifications {
                        request: NotificationRequest::Inspect {
                            query: query.clone(),
                            after: after.clone(),
                        },
                    });
                    for wait_ms in [0, MAX_NOTIFICATION_WAIT_MS] {
                        assert_request(Operation::Notifications {
                            request: NotificationRequest::Subscribe {
                                query: query.clone(),
                                after: after.clone(),
                                wait_ms,
                            },
                        });
                    }
                }
            }
        }
        for enabled in [Vec::new(), kinds.clone()] {
            assert_request(Operation::Notifications {
                request: NotificationRequest::PolicySet {
                    policy: NotificationPolicy {
                        scope: scope.clone(),
                        kinds: enabled,
                    },
                },
            });
        }
    }
    assert_request(Operation::Notifications {
        request: NotificationRequest::PolicyGet {},
    });
    assert_request(Operation::Notifications {
        request: NotificationRequest::Health {},
    });
}

#[test]
fn notification_validation_applies_to_both_encoder_and_untrusted_structural_decode() {
    let invalid = Request::new(Operation::Notifications {
        request: NotificationRequest::Subscribe {
            query: NotificationQuery::default(),
            after: None,
            wait_ms: MAX_NOTIFICATION_WAIT_MS + 1,
        },
    });
    assert!(Codec::new().encode_request(&invalid).is_err());

    fn unchecked_inspect(
        limit: u16,
        kinds: &[g::NotificationKind],
        store_id: &str,
        session: &str,
    ) -> Vec<u8> {
        let mut builder = Builder::new();
        let session = builder.create_string(session);
        let scope = g::NotificationScope::create(
            &mut builder,
            Some(session),
            None::<planus::Offset<str>>,
            None::<planus::Offset<str>>,
        );
        let kinds = builder.create_vector(kinds);
        let query =
            g::NotificationQuery::create(&mut builder, scope, kinds, limit, false, false, false);
        let store_id = builder.create_string(store_id);
        let cursor = g::NotificationCursor::create(&mut builder, store_id, 0, 0);
        let inspect = g::NotificationRequestInspect::create(&mut builder, query, Some(cursor));
        let request =
            g::NotificationRequest::create_notification_request_inspect(&mut builder, inspect);
        let notifications = g::OperationNotifications::create(&mut builder, request);
        let operation = g::Operation::create_operation_notifications(&mut builder, notifications);
        let root = g::Request::create(
            &mut builder,
            PROTOCOL_VERSION,
            operation,
            false,
            false,
            false,
        );
        builder.finish(root, None).to_vec()
    }
    let valid = unchecked_inspect(64, &[g::NotificationKind::Attention], "store", "session");
    let Operation::Notifications {
        request: NotificationRequest::Inspect { query, .. },
    } = decode_request(&valid).unwrap().operation
    else {
        panic!("expected notification inspection");
    };
    assert!(!query.include_channel_attention);
    assert!(!query.include_session_aggregates);
    assert!(!query.supports_channel_notes);
    for bytes in [
        unchecked_inspect(0, &[], "store", "session"),
        unchecked_inspect(65, &[], "store", "session"),
        unchecked_inspect(1, &[g::NotificationKind::Error; 2], "store", "session"),
        unchecked_inspect(1, &[g::NotificationKind::Error; 6], "store", "session"),
        unchecked_inspect(1, &[], "", "session"),
        unchecked_inspect(1, &[], &"s".repeat(257), "session"),
        unchecked_inspect(1, &[], "store", "bad\nsession"),
        unchecked_inspect(1, &[], "store", &"s".repeat(257)),
    ] {
        assert!(decode_request(&bytes).is_err());
    }
    let (_, operation_field) = root_field(&valid, 2);
    let operation = indirect(&valid, operation_field);
    let (_, request_field) = table_field(&valid, operation, 1);
    let inspect = indirect(&valid, request_field);
    let (_, query_field) = table_field(&valid, inspect, 0);
    let query = indirect(&valid, query_field);
    for (table, field) in [(operation, 1), (inspect, 0), (query, 0), (query, 1)] {
        let mut malformed = valid.clone();
        let (entry, _) = table_field(&malformed, table, field);
        malformed[entry..entry + 2].fill(0);
        assert!(decode_request(&malformed).is_err());
    }
    let mut unknown_request = valid.clone();
    let (_, request_tag) = table_field(&unknown_request, operation, 0);
    unknown_request[request_tag] = 255;
    assert!(decode_request(&unknown_request).is_err());
    let mut unknown_kind = valid;
    let (_, kinds_field) = table_field(&unknown_kind, query, 1);
    let kinds = indirect(&unknown_kind, kinds_field);
    unknown_kind[kinds + 4] = 255;
    assert!(decode_request(&unknown_kind).is_err());
    let all_idle = unchecked_inspect(
        1,
        &[
            g::NotificationKind::Attention,
            g::NotificationKind::Error,
            g::NotificationKind::Idle,
            g::NotificationKind::Done,
            g::NotificationKind::AllIdle,
        ],
        "store",
        "session",
    );
    assert!(decode_request(&all_idle).is_ok());
}

#[test]
fn appended_notification_union_preserves_existing_operation_ordinals() {
    let mut codec = Codec::new();
    for (operation, expected) in [
        (Operation::SessionInfo, 1),
        (Operation::Inspect, 6),
        (
            Operation::DaemonShutdown {
                daemon_id: "host".into(),
            },
            34,
        ),
        (
            Operation::Notifications {
                request: NotificationRequest::PolicyGet {},
            },
            35,
        ),
    ] {
        let bytes = codec.encode_request(&Request::new(operation)).unwrap();
        let (_, tag) = root_field(bytes, 1);
        assert_eq!(bytes[tag], expected);
    }
}

#[test]
fn agent_channel_requests_append_ordinals_and_roundtrip() {
    use crate::channels::{ChannelId, ChannelPost, ChannelRequest, ChannelSource, MessageId};

    let mut codec = Codec::new();
    for (request, tag) in [
        (
            AgentRequest::ChannelDirectPost {
                launch_id: "recipient".into(),
                post: Box::new(ChannelPost {
                    attachment_spans: Vec::new(),
                    idempotency_key: "key".into(),
                    text: "質問\n".into(),
                    intent: crate::channels::PostIntent::Note,
                    mentions: Vec::new(),
                    mention_spans: Vec::new(),
                    reply_to: Some(MessageId("parent".into())),
                    attachments: Vec::new(),
                    source: Some(Box::new(ChannelSource {
                        channel_id: ChannelId("source-channel".into()),
                        message_id: MessageId("source-message".into()),
                    })),
                    acknowledge_reply: true,
                    questions: Vec::new(),
                }),
            },
            17,
        ),
        (
            AgentRequest::ChannelAck {
                channel_id: ChannelId("channel".into()),
                message_id: MessageId("message".into()),
            },
            18,
        ),
        (
            AgentRequest::Channels {
                request: Box::new(ChannelRequest::History {
                    supports_attachment_spans: false,
                    supports_events: false,
                    supports_questions: false,
                    channel_id: ChannelId("channel".into()),
                    before: None,
                    after: Some(0),
                    limit: 10,
                    supports_file_attachments: true,
                }),
            },
            14,
        ),
        (
            AgentRequest::ChannelWake {
                batch_id: "wake:1".into(),
                max_body_bytes: None,
                include_source: false,
            },
            15,
        ),
        (
            AgentRequest::ChannelWake {
                batch_id: "wake:1".into(),
                max_body_bytes: Some(4),
                include_source: false,
            },
            15,
        ),
        (
            AgentRequest::ChannelWake {
                batch_id: "wake:1".into(),
                max_body_bytes: Some(4096),
                include_source: true,
            },
            15,
        ),
        (
            AgentRequest::ChannelWake {
                batch_id: "wake:1".into(),
                max_body_bytes: None,
                include_source: true,
            },
            15,
        ),
        (
            AgentRequest::ChannelRead {
                channel_id: ChannelId("channel".into()),
                message_id: MessageId("message".into()),
                offset: Some(0),
                max_bytes: Some(4096),
            },
            16,
        ),
        (
            AgentRequest::ChannelRead {
                channel_id: ChannelId("channel".into()),
                message_id: MessageId("message".into()),
                offset: None,
                max_bytes: None,
            },
            16,
        ),
    ] {
        let operation = Operation::Agent {
            launch_id: "launch".into(),
            token: "secret".into(),
            guard: None,
            request,
        };
        let framed = Request::new(operation);
        let bytes = codec.encode_request(&framed).unwrap();
        let (_, operation_value) = root_field(bytes, 2);
        let (_, agent_request_tag) = table_field(bytes, indirect(bytes, operation_value), 2);
        assert_eq!(bytes[agent_request_tag], tag);
        let decoded = decode_request(bytes).unwrap();
        assert_eq!(
            serde_json::to_value(framed).unwrap(),
            serde_json::to_value(decoded).unwrap()
        );
    }
}

#[test]
fn channel_wake_optional_fields_default_away_when_absent() {
    let operation = |max_body_bytes, include_source| Operation::Agent {
        launch_id: "launch".into(),
        token: "secret".into(),
        guard: None,
        request: AgentRequest::ChannelWake {
            batch_id: "wake:1".into(),
            max_body_bytes,
            include_source,
        },
    };
    let mut codec = Codec::new();
    let encoded = codec
        .encode_request(&Request::new(operation(Some(4), true)))
        .unwrap()
        .to_vec();
    let (_, operation_field) = root_field(&encoded, 2);
    let (_, agent_request_field) = table_field(&encoded, indirect(&encoded, operation_field), 3);
    let wake = indirect(&encoded, agent_request_field);
    let (body_limit_entry, body_limit_field) = table_field(&encoded, wake, 1);
    let (_, limit_value) = table_field(&encoded, indirect(&encoded, body_limit_field), 0);
    let (_, source_field) = table_field(&encoded, wake, 2);
    assert_eq!(encoded[source_field], 1);

    // The original vtable ends after batch_id, before the new optional field.
    let mut old = encoded.clone();
    let vtable = body_limit_entry - 6;
    old[vtable..vtable + 2].copy_from_slice(&6u16.to_le_bytes());
    assert_eq!(
        serde_json::to_value(decode_request(&old).unwrap()).unwrap(),
        serde_json::to_value(Request::new(operation(None, false))).unwrap(),
    );
    let legacy = serde_json::json!({"method": "channel_wake", "batch_id": "wake:1"});
    let decoded: AgentRequest = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), legacy);

    for invalid in [3u32, 4097] {
        let mut malformed = encoded.clone();
        malformed[limit_value..limit_value + 4].copy_from_slice(&invalid.to_le_bytes());
        assert!(decode_request(&malformed).is_err());
        assert!(
            codec
                .encode_request(&Request::new(operation(Some(invalid), true)))
                .is_err()
        );
    }
}

#[test]
fn registration_cannot_omit_the_session_instance_fence() {
    let request = Request::new(Operation::ClientRegister {
        session_id: "persistent-session".into(),
        daemon_id: "host-incarnation".into(),
        session_instance_id: "session-instance".into(),
    });
    let mut codec = Codec::new();
    let mut encoded = codec.encode_request(&request).unwrap().to_vec();
    let (_, operation_field) = root_field(&encoded, 2);
    let operation = indirect(&encoded, operation_field);
    let (instance_entry, _) = table_field(&encoded, operation, 2);
    encoded[instance_entry..instance_entry + 2].fill(0);
    assert!(decode_request(&encoded).is_err());
    assert!(
        serde_json::from_value::<Request>(serde_json::json!({
            "version": PROTOCOL_VERSION,
            "op": "client_register",
            "session_id": "persistent-session",
            "daemon_id": "host-incarnation"
        }))
        .is_err()
    );
}

#[test]
fn native_status_is_typed_bounded_and_round_trips_every_public_state() {
    let event = |event| Operation::HarnessEvent {
        launch_id: "launch".into(),
        token: "secret".into(),
        event,
    };
    assert_request(event(CaptureEvent::StatusEnroll {
        conversation_id: "session".into(),
        source: ConversationSource::OpencodePlugin,
    }));
    for state in [
        NativeStatusState::Idle,
        NativeStatusState::Working,
        NativeStatusState::Done,
        NativeStatusState::Blocked,
        NativeStatusState::Error,
        NativeStatusState::Clear,
    ] {
        for kind in [
            None,
            Some(NativeStatusKind::Permission),
            Some(NativeStatusKind::Question),
            Some(NativeStatusKind::Auth),
        ] {
            let status = NativeStatus { state, kind };
            let request = event(CaptureEvent::StatusReport {
                conversation_id: "session".into(),
                source: ConversationSource::OpencodePlugin,
                generation: 77,
                status,
            });
            if kind.is_some() && state != NativeStatusState::Blocked {
                assert!(Codec::new().encode_request(&Request::new(request)).is_err());
            } else {
                assert_request(request);
                assert_eq!(
                    serde_json::from_value::<NativeStatus>(serde_json::to_value(status).unwrap())
                        .unwrap(),
                    status
                );
            }
        }
    }
    for payload in [
        r#"{"state":"invented"}"#,
        r#"{"state":"blocked","kind":"invented"}"#,
        r#"{"state":"working","app":"foreign"}"#,
        r#"{"state":"working","id":"foreign"}"#,
    ] {
        assert!(serde_json::from_str::<NativeStatus>(payload).is_err());
    }
}

#[test]
fn ci_refresh_preserves_exact_source_identity() {
    for checked_ref in [None, Some("origin/feature/日本語".into())] {
        let operation = Operation::CiRefresh {
            target: CiRefreshTarget {
                pane_id: "owning-pane".into(),
                cwd: "/project/account-sensitive/subdirectory".into(),
                repository: ForgeRepository {
                    provider: ForgeProvider::Github,
                    host: "github.example.test".into(),
                    path: "owner/repository".into(),
                    web_url: "https://github.example.test/owner/repository".into(),
                },
                head_sha: "remote-tip".into(),
                local_head_sha: "unpublished-local-tip".into(),
                checked_ref,
            },
        };
        assert_request(operation.clone());
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let mut raw = operation.clone();
            let Operation::CiRefresh { target } = &mut raw else {
                unreachable!()
            };
            target.cwd = std::ffi::OsString::from_vec(b"/project/nonutf8-\xff".to_vec()).into();
            assert_request(raw);
        }
        let mut codec = Codec::new();
        let encoded = codec
            .encode_request(&Request::new(operation))
            .unwrap()
            .to_vec();
        let (_, operation_field) = root_field(&encoded, 2);
        let operation_table = indirect(&encoded, operation_field);
        // Dropped source identity must never decode as a broader refresh.
        for slot in [0, 1, 3, 4, 5, 6, 7] {
            let mut missing = encoded.clone();
            let (entry, _) = table_field(&missing, operation_table, slot);
            missing[entry..entry + 2].fill(0);
            assert!(decode_request(&missing).is_err());
        }
    }
}

#[test]
fn every_operation_and_optional_presence_roundtrips() {
    assert_request(Operation::SessionInfo);
    assert_request(Operation::DaemonInfo);
    assert_request(Operation::DaemonShutdown {
        daemon_id: "host-incarnation".into(),
    });
    for configured in [false, true] {
        for bootstrap in [false, true] {
            assert_request(Operation::SessionOpen {
                name: "work:日本語".into(),
                defaults: configured.then(|| {
                    Box::new(SpawnDefaults {
                        argv: vec!["/bin/sh".into(), "-i".into()],
                        cwd: "/work".into(),
                        home: "/home/user".into(),
                        isolated_environment: true,
                        shell: bootstrap.then(|| "/owner/shell".into()),
                    })
                }),
                initial: bootstrap.then(|| PaneSpawnSpec {
                    argv: vec!["/bin/sh".into(), "-i".into()],
                    cwd: "/work".into(),
                    home: "/home/user".into(),
                    isolated_environment: true,
                    title: None,
                    size: Size {
                        cols: 80,
                        rows: 24,
                        cell_width: 8,
                        cell_height: 16,
                    },
                }),
            });
        }
    }
    let placement = GraphicalPlacement {
        session_instance_id: "runtime".into(),
        workspace_id: "workspace".into(),
        window_id: String::new(),
        expected_revision: 23,
        split: None,
        new_window: true,
    };
    let split = GraphicalSplit {
        pane_id: "pane".into(),
        axis: Axis::Vertical,
        ratio: 400,
    };
    for (window_id, split) in [("window", None), ("", Some(split))] {
        let request = Request::new(Operation::GraphicalLaunch {
            spec: GraphicalLaunchSpec {
                placement: GraphicalPlacement {
                    window_id: window_id.into(),
                    split,
                    ..placement.clone()
                },
                title: "Graphical app".into(),
                argv: vec!["app".into()],
                cwd: "/".into(),
                width: 640,
                height: 480,
                shell_command: None,
            },
        });
        let error = Codec::new().encode_request(&request).unwrap_err();
        assert!(error.to_string().contains("a new window takes neither"));
    }
    for placement in [
        ChatPlacement::Current,
        ChatPlacement::Window,
        ChatPlacement::Beside {
            window_id: "window".into(),
            expected_revision: 23,
            split: GraphicalSplit {
                pane_id: "pane".into(),
                axis: Axis::Vertical,
                ratio: 400,
            },
        },
    ] {
        assert_request(Operation::ChatOpen {
            workspace_id: "workspace".into(),
            placement,
        });
    }
    assert_request(Operation::LayoutUpdate {
        workspace_id: "workspace".into(),
        window_id: "window".into(),
        expected_revision: 7,
        layout: Some(LayoutNode::Chat {
            pane_id: "chat".into(),
        }),
    });
    for (argv, shell_command) in [
        (vec!["app".into(), "literal *".into()], None),
        (
            vec![],
            Some("  printf '%s\\n' '雪 *' | cat > 'output file'  ".into()),
        ),
    ] {
        assert_request(Operation::GraphicalLaunch {
            spec: GraphicalLaunchSpec {
                placement: placement.clone(),
                title: "Graphical app".into(),
                argv,
                shell_command,
                cwd: "/tmp/native".into(),
                width: 1280,
                height: 720,
            },
        });
    }
    assert_request(Operation::ClientRegister {
        session_id: "日本語\0🦀".into(),
        daemon_id: "日本語\0🦀".into(),
        session_instance_id: "日本語\0🦀".into(),
    });
    assert_request(Operation::Client {
        authority: ClientAuthority {
            client_id: "日本語\0🦀".into(),
            token: "日本語\0🦀".into(),
        },
        request: Box::new(Operation::SessionInfo),
    });
    assert_request(Operation::ClientActivate {
        detach_others: true,
        agent_socket: None,
        widgets: false,
    });
    assert_request(Operation::ClientActivate {
        detach_others: false,
        agent_socket: None,
        widgets: true,
    });
    assert_request(Operation::ClientDetach);
    assert_request(Operation::Inspect);
    assert_request(Operation::Context { pane_id: None });
    assert_request(Operation::RecoveryList);
    assert_request(Operation::PaneResume {
        pane_id: "日本語\0🦀".into(),
        expected: HarnessRecovery {
            kind: HarnessKind::Goose,
            conversation_id: "日本語\0🦀".into(),
            cwd: "/tmp/native".into(),
        },
    });
    assert_request(Operation::HarnessBegin {
        kind: HarnessKind::Goose,
    });
    assert_request(Operation::HarnessEvent {
        launch_id: "日本語\0🦀".into(),
        token: "日本語\0🦀".into(),
        event: CaptureEvent::Bind {
            conversation_id: "日本語\0🦀".into(),
            source: ConversationSource::AgyMcp,
            expected_revision: None,
        },
    });
    assert_request(Operation::HarnessContext {
        launch_id: "日本語\0🦀".into(),
        token: "日本語\0🦀".into(),
    });
    assert_request(Operation::Agent {
        launch_id: "日本語\0🦀".into(),
        token: "日本語\0🦀".into(),
        guard: None,
        request: AgentRequest::Whoami { detail: false },
    });
    assert_request(Operation::WorkspaceCreate {
        name: None,
        initial: None,
    });
    assert_request(Operation::WorkspaceRename {
        workspace_id: "日本語\0🦀".into(),
        expected_revision: u64::MAX,
        name: "日本語\0🦀".into(),
    });
    assert_request(Operation::WorkspaceClose {
        workspace_id: "日本語\0🦀".into(),
        expected_revision: u64::MAX,
    });
    assert_request(Operation::WindowCreate {
        workspace_id: "日本語\0🦀".into(),
        expected_revision: u64::MAX,
        name: None,
        spec: PaneSpawnSpec {
            argv: vec!["日本語\0🦀".into()],
            cwd: "/tmp/native".into(),
            home: "/tmp/native".into(),
            size: Size {
                cols: 17,
                rows: 17,
                cell_width: 17,
                cell_height: 17,
            },
            title: None,
            isolated_environment: true,
        },
    });
    assert_request(Operation::WindowRename {
        workspace_id: "日本語\0🦀".into(),
        window_id: "日本語\0🦀".into(),
        expected_revision: u64::MAX,
        name: "日本語\0🦀".into(),
    });
    assert_request(Operation::WindowClose {
        workspace_id: "日本語\0🦀".into(),
        window_id: "日本語\0🦀".into(),
        expected_revision: u64::MAX,
    });
    assert_request(Operation::PaneSpawn {
        workspace_id: None,
        window_id: None,
        expected_revision: None,
        panes: vec![PaneSpawnEntry {
            reference: "日本語\0🦀".into(),
            spec: PaneSpawnSpec {
                argv: vec!["日本語\0🦀".into()],
                cwd: "/tmp/native".into(),
                home: "/tmp/native".into(),
                size: Size {
                    cols: 17,
                    rows: 17,
                    cell_width: 17,
                    cell_height: 17,
                },
                title: None,
                isolated_environment: true,
            },
        }],
        layout: None,
    });
    assert_request(Operation::PaneReopen {
        workspace_id: "日本語\0🦀".into(),
        window_id: "日本語\0🦀".into(),
        expected_revision: u64::MAX,
        pane_id: "日本語\0🦀".into(),
        spec: PaneSpawnSpec {
            argv: vec!["日本語\0🦀".into()],
            cwd: "/tmp/native".into(),
            home: "/tmp/native".into(),
            size: Size {
                cols: 17,
                rows: 17,
                cell_width: 17,
                cell_height: 17,
            },
            title: None,
            isolated_environment: true,
        },
    });
    assert_request(Operation::PaneTerminate {
        pane_id: "日本語\0🦀".into(),
    });
    assert_request(Operation::PaneForget {
        pane_id: "日本語\0🦀".into(),
    });
    assert_request(Operation::PaneRename {
        pane_id: "日本語\0🦀".into(),
        title: "日本語\0🦀".into(),
    });
    assert_request(Operation::LayoutUpdate {
        workspace_id: "日本語\0🦀".into(),
        window_id: "日本語\0🦀".into(),
        expected_revision: u64::MAX,
        layout: None,
    });
    for placement in [
        GuiPlacement::Replace,
        GuiPlacement::Right,
        GuiPlacement::Down,
        GuiPlacement::Window,
    ] {
        assert_request(Operation::PaneGuiLaunch {
            placement,
            argv: vec!["xterm".into(), "".into(), "$(literal); --flag".into()],
            cwd: "/tmp/native".into(),
        });
    }
    assert_request(Operation::Pane {
        pane_id: "日本語\0🦀".into(),
        request: PaneRequest::Inspect,
    });
    assert_request(Operation::Wait {
        after: u64::MAX,
        wait_ms: u64::MAX,
    });
    assert_request(Operation::Shutdown);
    assert_request(Operation::SessionInfo);
    assert_request(Operation::ClientRegister {
        session_id: "日本語\0🦀".into(),
        daemon_id: "日本語\0🦀".into(),
        session_instance_id: "日本語\0🦀".into(),
    });
    assert_request(Operation::Client {
        authority: ClientAuthority {
            client_id: "日本語\0🦀".into(),
            token: "日本語\0🦀".into(),
        },
        request: Box::new(Operation::SessionInfo),
    });
    assert_request(Operation::ClientActivate {
        detach_others: true,
        agent_socket: Some("/tmp/native".into()),
        widgets: false,
    });
    assert_request(Operation::ClientDetach);
    assert_request(Operation::Inspect);
    assert_request(Operation::Context {
        pane_id: Some("日本語\0🦀".into()),
    });
    assert_request(Operation::RecoveryList);
    assert_request(Operation::PaneResume {
        pane_id: "日本語\0🦀".into(),
        expected: HarnessRecovery {
            kind: HarnessKind::Goose,
            conversation_id: "日本語\0🦀".into(),
            cwd: "/tmp/native".into(),
        },
    });
    assert_request(Operation::HarnessBegin {
        kind: HarnessKind::Goose,
    });
    assert_request(Operation::HarnessEvent {
        launch_id: "日本語\0🦀".into(),
        token: "日本語\0🦀".into(),
        event: CaptureEvent::Bind {
            conversation_id: "日本語\0🦀".into(),
            source: ConversationSource::AgyMcp,
            expected_revision: None,
        },
    });
    assert_request(Operation::HarnessContext {
        launch_id: "日本語\0🦀".into(),
        token: "日本語\0🦀".into(),
    });
    assert_request(Operation::Agent {
        launch_id: "日本語\0🦀".into(),
        token: "日本語\0🦀".into(),
        guard: None,
        request: AgentRequest::Whoami { detail: false },
    });
    assert_request(Operation::WorkspaceCreate {
        name: Some("日本語\0🦀".into()),
        initial: Some(PaneSpawnSpec {
            argv: vec!["日本語\0🦀".into()],
            cwd: "/tmp/native".into(),
            home: "/tmp/native".into(),
            size: Size {
                cols: 17,
                rows: 17,
                cell_width: 17,
                cell_height: 17,
            },
            title: None,
            isolated_environment: true,
        }),
    });
    assert_request(Operation::WorkspaceRename {
        workspace_id: "日本語\0🦀".into(),
        expected_revision: u64::MAX,
        name: "日本語\0🦀".into(),
    });
    assert_request(Operation::WorkspaceClose {
        workspace_id: "日本語\0🦀".into(),
        expected_revision: u64::MAX,
    });
    assert_request(Operation::WindowCreate {
        workspace_id: "日本語\0🦀".into(),
        expected_revision: u64::MAX,
        name: Some("日本語\0🦀".into()),
        spec: PaneSpawnSpec {
            argv: vec!["日本語\0🦀".into()],
            cwd: "/tmp/native".into(),
            home: "/tmp/native".into(),
            size: Size {
                cols: 17,
                rows: 17,
                cell_width: 17,
                cell_height: 17,
            },
            title: Some("日本語\0🦀".into()),
            isolated_environment: true,
        },
    });
    assert_request(Operation::WindowRename {
        workspace_id: "日本語\0🦀".into(),
        window_id: "日本語\0🦀".into(),
        expected_revision: u64::MAX,
        name: "日本語\0🦀".into(),
    });
    assert_request(Operation::WindowClose {
        workspace_id: "日本語\0🦀".into(),
        window_id: "日本語\0🦀".into(),
        expected_revision: u64::MAX,
    });
    assert_request(Operation::PaneSpawn {
        workspace_id: Some("日本語\0🦀".into()),
        window_id: Some("日本語\0🦀".into()),
        expected_revision: Some(u64::MAX),
        panes: vec![PaneSpawnEntry {
            reference: "日本語\0🦀".into(),
            spec: PaneSpawnSpec {
                argv: vec!["日本語\0🦀".into()],
                cwd: "/tmp/native".into(),
                home: "/tmp/native".into(),
                size: Size {
                    cols: 17,
                    rows: 17,
                    cell_width: 17,
                    cell_height: 17,
                },
                title: Some("日本語\0🦀".into()),
                isolated_environment: true,
            },
        }],
        layout: Some(SpawnLayoutNode::New {
            reference: "日本語\0🦀".into(),
        }),
    });
    assert_request(Operation::PaneReopen {
        workspace_id: "日本語\0🦀".into(),
        window_id: "日本語\0🦀".into(),
        expected_revision: u64::MAX,
        pane_id: "日本語\0🦀".into(),
        spec: PaneSpawnSpec {
            argv: vec!["日本語\0🦀".into()],
            cwd: "/tmp/native".into(),
            home: "/tmp/native".into(),
            size: Size {
                cols: 17,
                rows: 17,
                cell_width: 17,
                cell_height: 17,
            },
            title: Some("日本語\0🦀".into()),
            isolated_environment: true,
        },
    });
    assert_request(Operation::PaneTerminate {
        pane_id: "日本語\0🦀".into(),
    });
    assert_request(Operation::PaneForget {
        pane_id: "日本語\0🦀".into(),
    });
    assert_request(Operation::PaneRename {
        pane_id: "日本語\0🦀".into(),
        title: "日本語\0🦀".into(),
    });
    assert_request(Operation::LayoutUpdate {
        workspace_id: "日本語\0🦀".into(),
        window_id: "日本語\0🦀".into(),
        expected_revision: u64::MAX,
        layout: Some(LayoutNode::Leaf {
            pane_id: "日本語\0🦀".into(),
        }),
    });
    assert_request(Operation::Pane {
        pane_id: "日本語\0🦀".into(),
        request: PaneRequest::Inspect,
    });
    assert_request(Operation::Wait {
        after: u64::MAX,
        wait_ms: u64::MAX,
    });
    assert_request(Operation::Shutdown);
}

#[test]
fn every_nested_request_variant_roundtrips() {
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Inspect,
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Attach {
            spec: ViewSpec {
                size: Size {
                    cols: 17,
                    rows: 17,
                    cell_width: 17,
                    cell_height: 17,
                },
                interactive: true,
                visible: true,
                input: true,
                clipboard: true,
                kitty_graphics: true,
            },
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Update {
            view_id: "日本語\0🦀".into(),
            spec: ViewSpec {
                size: Size {
                    cols: 17,
                    rows: 17,
                    cell_width: 17,
                    cell_height: 17,
                },
                interactive: true,
                visible: true,
                input: true,
                clipboard: true,
                kitty_graphics: false,
            },
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Detach {
            view_id: "日本語\0🦀".into(),
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Poll {
            view_id: "日本語\0🦀".into(),
            after: u64::MAX,
            frame_after: u64::MAX,
            resources: vec![ImageKey {
                id: 17,
                generation: u64::MAX,
            }],
            snapshot_after: u64::MAX,
            wait_ms: u64::MAX,
            row_deltas: true,
            scene_encoding: Some("日本語\0🦀".into()),
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Pin {
            view_id: "日本語\0🦀".into(),
            size: Some(Size {
                cols: 17,
                rows: 17,
                cell_width: 17,
                cell_height: 17,
            }),
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Input {
            view_id: "日本語\0🦀".into(),
            data: vec![0, 255, 10, 128],
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Paste {
            view_id: "日本語\0🦀".into(),
            data: vec![0, 255, 10, 128],
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::PasteContents {
            view_id: "日本語\0🦀".into(),
            contents: vec![ClipboardContent {
                mime: "日本語\0🦀".into(),
                data: vec![0, 255, 10, 128],
            }],
            location: ClipboardLocation::Primary,
            allow_unsafe: true,
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Key {
            view_id: "日本語\0🦀".into(),
            event: KeyEvent {
                key: "日本語\0🦀".into(),
                modifiers: 17,
                text: "日本語\0🦀".into(),
                action: KeyAction::Repeat,
                unshifted_codepoint: 17,
            },
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Mouse {
            view_id: "日本語\0🦀".into(),
            event: MouseEvent {
                x: -1.25,
                y: -1.25,
                modifiers: 17,
                button: MouseButton::Forward,
                action: MouseAction::Motion,
            },
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Focus {
            view_id: "日本語\0🦀".into(),
            focused: true,
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Scroll {
            view_id: "日本語\0🦀".into(),
            delta: -9223372036854775807,
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Select {
            view_id: "日本語\0🦀".into(),
            event: SelectionEvent {
                action: SelectionAction::Tick,
                x: -1.25,
                y: -1.25,
                modifiers: 17,
                time_ms: u64::MAX,
            },
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::CopySelection {
            view_id: "日本語\0🦀".into(),
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Search {
            view_id: "日本語\0🦀".into(),
            action: SearchAction::Query {
                text: "日本語\0🦀".into(),
            },
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Clipboard {
            view_id: "日本語\0🦀".into(),
            request_id: "日本語\0🦀".into(),
            response: ClipboardResponse {
                result: ClipboardResult::IoError,
                contents: vec![ClipboardContent {
                    mime: "日本語\0🦀".into(),
                    data: vec![0, 255, 10, 128],
                }],
                available: vec!["日本語\0🦀".into()],
                remember: true,
            },
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Colors {
            view_id: "日本語\0🦀".into(),
            foreground: Some([0, 127, 255]),
            background: Some([255, 127, 0]),
            cursor: Some([0, 127, 255]),
            palette: Some((0..=255).map(|value| [value, 127, 255]).collect()),
            ansi: Some(std::array::from_fn(|index| [255, 0, index as u8])),
            observed_ansi: Some(std::array::from_fn(|index| [0, index as u8, 255])),
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Terminate {
            view_id: "日本語\0🦀".into(),
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Shutdown,
    });
    assert_request(Operation::Agent {
        launch_id: "launch".into(),
        token: "secret".into(),
        guard: None,
        request: AgentRequest::Whoami { detail: true },
    });
    assert_request(Operation::Agent {
        launch_id: "launch".into(),
        token: "secret".into(),
        guard: None,
        request: AgentRequest::Control {
            request: Box::new(Operation::SessionInfo),
            scope: AgentScope::All,
            reply: control::ControlReply::Full,
        },
    });
    assert_request(Operation::Agent {
        launch_id: "launch".into(),
        token: "secret".into(),
        guard: None,
        request: AgentRequest::SetTitle {
            title: "日本語\0🦀".into(),
        },
    });
    assert_request(Operation::Agent {
        launch_id: "launch".into(),
        token: "secret".into(),
        guard: None,
        request: AgentRequest::DiscoverAgents {
            scope: AgentScope::All,
            detail: true,
            launch_id: Some("日本語\0🦀".into()),
            pane_id: Some("日本語\0🦀".into()),
            after: Some("日本語\0🦀".into()),
            limit: Some(usize::MAX),
        },
    });
    assert_request(Operation::Agent {
        launch_id: "launch".into(),
        token: "secret".into(),
        guard: None,
        request: AgentRequest::ReceiverRegister {
            session_id: "日本語\0🦀".into(),
            mode: AgentReceiverMode::FutureTurn,
            pid: 17,
        },
    });
    assert_request(Operation::Agent {
        launch_id: "launch".into(),
        token: "secret".into(),
        guard: None,
        request: AgentRequest::ReceiverSubscribe {
            receiver_id: "日本語\0🦀".into(),
            wait_ms: u64::MAX,
        },
    });
    assert_request(Operation::Agent {
        launch_id: "launch".into(),
        token: "secret".into(),
        guard: None,
        request: AgentRequest::WakeValidate {
            receiver_id: "日本語\0🦀".into(),
            notification_id: "日本語\0🦀".into(),
            generation: u64::MAX,
        },
    });
    assert_request(Operation::Agent {
        launch_id: "launch".into(),
        token: "secret".into(),
        guard: None,
        request: AgentRequest::WakeOutcome {
            receiver_id: "日本語\0🦀".into(),
            notification_id: "日本語\0🦀".into(),
            generation: u64::MAX,
            outcome: AgentWakeOutcome::Accepted,
        },
    });
    assert_request(Operation::HarnessEvent {
        launch_id: "launch".into(),
        token: "secret".into(),
        event: CaptureEvent::Bind {
            conversation_id: "日本語\0🦀".into(),
            source: ConversationSource::AgyMcp,
            expected_revision: None,
        },
    });
    assert_request(Operation::HarnessEvent {
        launch_id: "launch".into(),
        token: "secret".into(),
        event: CaptureEvent::Error {
            message: "日本語\0🦀".into(),
        },
    });
    assert_request(Operation::HarnessEvent {
        launch_id: "launch".into(),
        token: "secret".into(),
        event: CaptureEvent::End,
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Search {
            view_id: "view".into(),
            action: SearchAction::Query {
                text: "日本語\0🦀".into(),
            },
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Search {
            view_id: "view".into(),
            action: SearchAction::Next,
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Search {
            view_id: "view".into(),
            action: SearchAction::Previous,
        },
    });
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Search {
            view_id: "view".into(),
            action: SearchAction::Clear,
        },
    });
    assert_request(Operation::Agent {
        launch_id: "launch".into(),
        token: "token".into(),
        guard: None,
        request: AgentRequest::WakeOutcome {
            receiver_id: "receiver".into(),
            notification_id: "notification".into(),
            generation: u64::MAX,
            outcome: AgentWakeOutcome::Accepted,
        },
    });
    assert_request(Operation::Agent {
        launch_id: "launch".into(),
        token: "token".into(),
        guard: None,
        request: AgentRequest::WakeOutcome {
            receiver_id: "receiver".into(),
            notification_id: "notification".into(),
            generation: u64::MAX,
            outcome: AgentWakeOutcome::Failed {
                reason: "日本語\0🦀".into(),
            },
        },
    });
    assert_request(Operation::Agent {
        launch_id: "launch".into(),
        token: "token".into(),
        guard: None,
        request: AgentRequest::WakeOutcome {
            receiver_id: "receiver".into(),
            notification_id: "notification".into(),
            generation: u64::MAX,
            outcome: AgentWakeOutcome::Unknown {
                reason: "日本語\0🦀".into(),
            },
        },
    });
    assert_request(Operation::LayoutUpdate {
        workspace_id: "workspace".into(),
        window_id: "window".into(),
        expected_revision: u64::MAX,
        layout: Some(LayoutNode::Split {
            axis: Axis::Vertical,
            ratio: 17,
            first: Box::new(LayoutNode::Leaf {
                pane_id: "日本語\0🦀".into(),
            }),
            second: Box::new(LayoutNode::Leaf {
                pane_id: "日本語\0🦀".into(),
            }),
        }),
    });
}

#[test]
fn frame_admission_rejects_before_reading_payload() {
    let frame = encode_frame(Kind::Request, b"payload").unwrap();
    for (range, replacement) in [
        (0..4, b"NOPE".to_vec()),
        (4..8, (PROTOCOL_VERSION - 1).to_le_bytes().to_vec()),
        (8..9, vec![255]),
        (8..9, vec![Kind::Response as u8]),
        (9..12, vec![0, 1, 0]),
        (12..16, ((MAX_REQUEST + 1) as u32).to_le_bytes().to_vec()),
        (16..24, (1u64 << 63).to_le_bytes().to_vec()),
    ] {
        let mut invalid = frame.clone();
        invalid[range].copy_from_slice(&replacement);
        let mut reader = Cursor::new(invalid);
        assert!(read_frame(&mut reader, Kind::Request, MAX_REQUEST).is_err());
        assert_eq!(reader.position(), HEADER_LEN as u64);
    }
    let mut reader = Cursor::new(frame);
    assert!(read_frame(&mut reader, Kind::Request, 3).is_err());
    assert_eq!(reader.position(), HEADER_LEN as u64);
}

#[test]
fn framed_truncation_is_detected_at_every_boundary_and_coalescing_is_exact() {
    let mut codec = Codec::new();
    let bytes = codec
        .encode_request(&Request::new(Operation::Pane {
            pane_id: "pane".into(),
            request: PaneRequest::Paste {
                view_id: "view".into(),
                data: vec![0, 255, 10, 127],
            },
        }))
        .unwrap();
    let mut frame = encode_frame(Kind::Request, bytes).unwrap();
    for length in 0..frame.len() {
        assert!(
            read_frame(
                &mut Cursor::new(&frame[..length]),
                Kind::Request,
                MAX_REQUEST
            )
            .is_err(),
            "accepted truncation at {length}"
        );
    }
    let first_length = frame.len();
    frame.extend_from_slice(&encode_frame(Kind::ClientEvent, b"next").unwrap());
    let mut reader = Cursor::new(frame);
    let payload = read_frame(&mut reader, Kind::Request, MAX_REQUEST).unwrap();
    decode_request(&payload).unwrap();
    assert_eq!(reader.position(), first_length as u64);
    assert_eq!(
        read_frame(&mut reader, Kind::ClientEvent, MAX_CLIENT_EVENT).unwrap(),
        b"next"
    );
    for length in 0..4 {
        assert!(decode_request(&payload[..length]).is_err());
    }
}

fn root_field(bytes: &[u8], slot: usize) -> (usize, usize) {
    let table = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
    table_field(bytes, table, slot)
}

fn table_field(bytes: &[u8], table: usize, slot: usize) -> (usize, usize) {
    let backwards = i32::from_le_bytes(bytes[table..table + 4].try_into().unwrap());
    let vtable = usize::try_from(table as i64 - i64::from(backwards)).unwrap();
    let entry = vtable + 4 + slot * 2;
    let field = table + u16::from_le_bytes(bytes[entry..entry + 2].try_into().unwrap()) as usize;
    (entry, field)
}

fn indirect(bytes: &[u8], field: usize) -> usize {
    field + u32::from_le_bytes(bytes[field..field + 4].try_into().unwrap()) as usize
}

#[test]
fn malformed_native_frame_rejects_unknown_wake_policy_tags() {
    let mut b = Builder::new();
    let channel = b.create_string("channel");
    let settings = g::ChannelSettings::create(
        &mut b,
        g::WakePolicy::CoordinatorFirst,
        g::WakePolicy::AddressedOnly,
        false,
        false,
        false,
        false,
    );
    let update = g::ChannelRequestSetSettings::create(&mut b, channel, settings);
    let request = g::ChannelRequest::create_channel_request_set_settings(&mut b, update);
    let channels = g::OperationChannels::create(&mut b, request, true, true);
    let operation = g::Operation::create_operation_channels(&mut b, channels);
    let root = g::Request::create(&mut b, PROTOCOL_VERSION, operation, false, false, false);
    let body = b.finish(root, None);
    let (_, operation) = root_field(body, 2);
    let (_, request) = table_field(body, indirect(body, operation), 1);
    let (_, settings) = table_field(body, indirect(body, request), 1);
    let settings = indirect(body, settings);
    let mut frame = encode_frame(Kind::Request, body).unwrap();
    assert!(decode_request(body).is_ok());

    for (slot, valid_tag) in [(0, 4), (1, 2)] {
        let (_, tag) = table_field(body, settings, slot);
        assert_eq!(frame[HEADER_LEN + tag], valid_tag);
        frame[HEADER_LEN + tag] = u8::MAX;
        let payload = read_frame(&mut frame.as_slice(), Kind::Request, MAX_REQUEST).unwrap();
        let error = decode_request(&payload).unwrap_err();
        let planus = error.downcast_ref::<planus::Error>().unwrap();
        assert!(matches!(
            planus.error_kind,
            planus::errors::ErrorKind::UnknownEnumTag { source }
                if source.tag == i128::from(u8::MAX)
        ));
        frame[HEADER_LEN + tag] = valid_tag;
    }
}

#[test]
fn retired_agent_message_tags_fail_closed() {
    use crate::channels::{ChannelId, MessageId};

    let request = Request::new(Operation::Agent {
        launch_id: "launch".into(),
        token: "secret".into(),
        guard: None,
        request: AgentRequest::ChannelAck {
            channel_id: ChannelId("channel".into()),
            message_id: MessageId("message".into()),
        },
    });
    let mut codec = Codec::new();
    let mut encoded = codec.encode_request(&request).unwrap().to_vec();
    let (_, operation) = root_field(&encoded, 2);
    let (_, tag) = table_field(&encoded, indirect(&encoded, operation), 2);
    for retired in [5, 6, 7, 8, 13] {
        encoded[tag] = retired;
        let error = decode_request(&encoded).unwrap_err();
        assert_eq!(error.to_string(), "retired agent messaging request");
    }
}

#[test]
fn required_operations_and_unknown_union_tags_fail_closed() {
    let mut codec = Codec::new();
    let bytes = codec
        .encode_request(&Request::new(Operation::Inspect))
        .unwrap()
        .to_vec();
    let mut absent = bytes.clone();
    let (entry, _) = root_field(&absent, 2);
    absent[entry..entry + 2].fill(0);
    assert!(decode_request(&absent).is_err());
    let mut unknown = bytes;
    let (_, tag) = root_field(&unknown, 1);
    unknown[tag] = 255;
    assert!(decode_request(&unknown).is_err());
}

#[test]
fn malformed_optional_layout_cannot_become_a_layout_clear() {
    let mut codec = Codec::new();
    let request = Request::new(Operation::LayoutUpdate {
        workspace_id: "workspace".into(),
        window_id: "window".into(),
        expected_revision: 7,
        layout: Some(LayoutNode::Leaf {
            pane_id: "pane".into(),
        }),
    });
    let valid = codec.encode_request(&request).unwrap().to_vec();
    let (_, operation) = root_field(&valid, 2);
    let operation = indirect(&valid, operation);
    let (_, wrapper) = table_field(&valid, operation, 3);
    let wrapper = indirect(&valid, wrapper);
    for discriminator in [1, 255] {
        let mut malformed = valid.clone();
        let (_, tag) = table_field(&malformed, wrapper, 0);
        let (entry, _) = table_field(&malformed, wrapper, 1);
        malformed[tag] = discriminator;
        malformed[entry..entry + 2].fill(0);
        let decoded = decode_request(&malformed);
        assert!(
            decoded.is_err(),
            "malformed layout was accepted: {decoded:?}"
        );
    }
}

#[test]
fn malformed_optional_spawn_layout_cannot_become_absent() {
    let mut codec = Codec::new();
    let request = Request::new(Operation::PaneSpawn {
        workspace_id: Some("workspace".into()),
        window_id: Some("window".into()),
        expected_revision: Some(7),
        panes: vec![spawn_entry("new")],
        layout: Some(SpawnLayoutNode::New {
            reference: "new".into(),
        }),
    });
    let valid = codec.encode_request(&request).unwrap().to_vec();
    let (_, operation) = root_field(&valid, 2);
    let operation = indirect(&valid, operation);
    let (_, wrapper) = table_field(&valid, operation, 4);
    let wrapper = indirect(&valid, wrapper);
    for discriminator in [0, 1, 2, 3, 255] {
        for missing_value in [false, true] {
            if !missing_value && matches!(discriminator, 1..=3) {
                continue;
            }
            let mut malformed = valid.clone();
            let (_, tag) = table_field(&malformed, wrapper, 0);
            let (entry, _) = table_field(&malformed, wrapper, 1);
            malformed[tag] = discriminator;
            if missing_value {
                malformed[entry..entry + 2].fill(0);
            }
            assert!(decode_request(&malformed).is_err());
        }
    }
}

#[test]
fn required_spawn_entries_and_recursive_layout_values_fail_closed() {
    let mut codec = Codec::new();
    let request = Request::new(Operation::PaneSpawn {
        workspace_id: Some("workspace".into()),
        window_id: Some("window".into()),
        expected_revision: Some(7),
        panes: vec![spawn_entry("new")],
        layout: Some(SpawnLayoutNode::Split {
            axis: Axis::Horizontal,
            ratio: 500,
            first: Box::new(SpawnLayoutNode::Existing {
                pane_id: "existing".into(),
            }),
            second: Box::new(SpawnLayoutNode::New {
                reference: "new".into(),
            }),
        }),
    });
    let valid = codec.encode_request(&request).unwrap().to_vec();
    let (_, operation) = root_field(&valid, 2);
    let operation = indirect(&valid, operation);
    let (_, entries) = table_field(&valid, operation, 3);
    let entries = indirect(&valid, entries);
    let entry = indirect(&valid, entries + 4);
    let (_, wrapper) = table_field(&valid, operation, 4);
    let wrapper = indirect(&valid, wrapper);
    let (_, layout) = table_field(&valid, wrapper, 1);
    let layout = indirect(&valid, layout);
    let (_, existing) = table_field(&valid, layout, 3);
    let existing = indirect(&valid, existing);
    let (_, new) = table_field(&valid, layout, 5);
    let new = indirect(&valid, new);
    for (table, slot) in [
        (operation, 3), // Required batch vector.
        (entry, 0),     // Required local reference.
        (entry, 1),     // Required spawn specification.
        (layout, 3),    // Required first child value.
        (layout, 5),    // Required second child value.
        (existing, 0),  // Required existing-leaf pane ID.
        (new, 0),       // Required new-leaf reference.
    ] {
        let mut malformed = valid.clone();
        let (entry, _) = table_field(&malformed, table, slot);
        malformed[entry..entry + 2].fill(0);
        assert!(decode_request(&malformed).is_err());
    }
    for slot in [2, 4] {
        let mut malformed = valid.clone();
        let (_, tag) = table_field(&malformed, layout, slot);
        malformed[tag] = 255;
        assert!(decode_request(&malformed).is_err());
    }
}

#[test]
fn spawn_layout_decode_and_encode_obey_aggregate_and_depth_budgets() {
    let mut builder = Builder::new();
    let reference = builder.create_string("x".repeat(64));
    let leaf = g::SpawnLayoutNodeNew::create(&mut builder, reference);
    let mut layout = g::SpawnLayoutNode::create_spawn_layout_node_new(&mut builder, leaf);
    // Repeated offsets are tiny on the wire but must not expand exponentially.
    for _ in 0..10 {
        let split =
            g::SpawnLayoutNodeSplit::create(&mut builder, g::Axis::Horizontal, 500, layout, layout);
        layout = g::SpawnLayoutNode::create_spawn_layout_node_split(&mut builder, split);
    }
    let root = g::OptionalSpawnLayout::create(&mut builder, layout);
    let root = g::OptionalSpawnLayoutRef::read_as_root(builder.finish(root, None)).unwrap();
    assert!(
        operations::read_spawn_layout_node(root.value().unwrap(), &mut Budget::new(1024), 0)
            .is_err()
    );
    let mut layout = SpawnLayoutNode::New {
        reference: "new".into(),
    };
    for _ in 0..130 {
        layout = SpawnLayoutNode::Split {
            axis: Axis::Vertical,
            ratio: 500,
            first: Box::new(SpawnLayoutNode::Existing {
                pane_id: "existing".into(),
            }),
            second: Box::new(layout),
        };
    }
    assert!(
        Codec::new()
            .encode_request(&Request::new(Operation::PaneSpawn {
                workspace_id: Some("workspace".into()),
                window_id: Some("window".into()),
                expected_revision: Some(7),
                panes: vec![spawn_entry("new")],
                layout: Some(layout),
            }))
            .is_err()
    );
}

#[test]
fn accounted_request_decode_bounds_owned_expansion_without_rejecting_small_controls() {
    fn decode_with_allowance(bytes: &[u8], allowance: usize) -> Result<(Request, usize)> {
        let mut charged = 0;
        let request = decode_request_charged(bytes, &mut |bytes| {
            ensure!(bytes <= allowance - charged, "caller allocation allowance");
            charged += bytes;
            Ok(())
        })?;
        Ok((request, charged))
    }
    let mut codec = Codec::new();
    let bytes = codec
        .encode_request(&Request::new(Operation::SessionInfo))
        .unwrap();
    let (decoded, charge) = decode_with_allowance(bytes, 1024).unwrap();
    assert!(matches!(decoded.operation, Operation::SessionInfo));
    assert!(charge > 0 && charge < 1024);
    assert!(decode_with_allowance(bytes, charge - 1).is_err());
    let (decoded, exact) = decode_with_allowance(bytes, charge).unwrap();
    assert!(matches!(decoded.operation, Operation::SessionInfo));
    assert_eq!(exact, charge);

    let mut builder = Builder::new();
    let reference = builder.create_string("x".repeat(64));
    let leaf = g::SpawnLayoutNodeNew::create(&mut builder, reference);
    let mut layout = g::SpawnLayoutNode::create_spawn_layout_node_new(&mut builder, leaf);
    for _ in 0..10 {
        let split =
            g::SpawnLayoutNodeSplit::create(&mut builder, g::Axis::Horizontal, 500, layout, layout);
        layout = g::SpawnLayoutNode::create_spawn_layout_node_split(&mut builder, split);
    }
    let layout = g::OptionalSpawnLayout::create(&mut builder, layout);
    let entries: Vec<planus::Offset<g::PaneSpawnEntry>> = Vec::new();
    let panes = builder.create_vector(&entries);
    let spawn = g::OperationPaneSpawn::create(
        &mut builder,
        None::<planus::Offset<str>>,
        None::<planus::Offset<str>>,
        None::<planus::Offset<g::OptionalU64>>,
        panes,
        Some(layout),
    );
    let operation = g::Operation::create_operation_pane_spawn(&mut builder, spawn);
    let root = g::Request::create(
        &mut builder,
        PROTOCOL_VERSION,
        operation,
        false,
        false,
        false,
    );
    let bytes = builder.finish(root, None);
    // The aliased DAG is compact, but its independently owned leaves are not.
    assert!(bytes.len() < 4096);
    assert!(decode_with_allowance(bytes, 4096).is_err());
    let (request, charged) = decode_with_allowance(bytes, usize::MAX).unwrap();
    let Operation::PaneSpawn { layout, .. } = request.operation else {
        panic!("wrong operation")
    };
    fn leaves(layout: &SpawnLayoutNode) -> usize {
        match layout {
            SpawnLayoutNode::New { reference } => {
                assert_eq!(reference, &"x".repeat(64));
                1
            }
            SpawnLayoutNode::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                assert_eq!(*axis, Axis::Horizontal);
                assert_eq!(*ratio, 500);
                leaves(first) + leaves(second)
            }
            _ => panic!("unexpected layout node"),
        }
    }
    assert_eq!(leaves(&layout.unwrap()), 1024);
    assert!(charged > 4096);
    assert!(decode_request(bytes).is_ok());
}

fn spawn_entry(reference: &str) -> PaneSpawnEntry {
    PaneSpawnEntry {
        reference: reference.into(),
        spec: PaneSpawnSpec {
            argv: vec!["/bin/sh".into()],
            cwd: "/tmp".into(),
            home: "/tmp".into(),
            size: Size {
                cols: 80,
                rows: 24,
                cell_width: 8,
                cell_height: 16,
            },
            title: None,
            isolated_environment: true,
        },
    }
}

#[test]
fn mixed_spawn_layout_and_result_mapping_roundtrip() {
    assert_request(Operation::PaneSpawn {
        workspace_id: Some("workspace".into()),
        window_id: Some("window".into()),
        expected_revision: Some(7),
        panes: vec![spawn_entry("codex"), spawn_entry("claude")],
        layout: Some(SpawnLayoutNode::Split {
            axis: Axis::Horizontal,
            ratio: 500,
            first: Box::new(SpawnLayoutNode::Existing {
                pane_id: "existing".into(),
            }),
            second: Box::new(SpawnLayoutNode::Split {
                axis: Axis::Vertical,
                ratio: 600,
                first: Box::new(SpawnLayoutNode::New {
                    reference: "codex".into(),
                }),
                second: Box::new(SpawnLayoutNode::New {
                    reference: "claude".into(),
                }),
            }),
        }),
    });
    let result = RegistryResult {
        registry: RegistrySnapshot {
            graphical_panes: Vec::new(),
            chat_panes: Vec::new(),
            revision: 8,
            workspaces: vec![],
            panes: vec![],
        },
        created_panes: [
            ("codex".into(), "pane-one".into()),
            ("claude".into(), "pane-two".into()),
        ]
        .into(),
        pane_id: None,
        workspace_id: Some("workspace".into()),
        window_id: Some("window".into()),
    };
    let response = Response {
        version: PROTOCOL_VERSION,
        ok: true,
        result: Some(serde_json::to_value(&result).unwrap().into()),
        error: None,
        failure: None,
    };
    let mut codec = Codec::new();
    let decoded = decode_response(codec.encode_response(&response).unwrap()).unwrap();
    let decoded: RegistryResult =
        serde_json::from_value(decoded.result.unwrap().into_json().unwrap()).unwrap();
    assert_eq!(decoded.created_panes, result.created_panes);
    assert!(decoded.pane_id.is_none());
    let mut absent = serde_json::to_value(&result).unwrap();
    absent.as_object_mut().unwrap().remove("created_panes");
    let absent: RegistryResult = serde_json::from_value(absent).unwrap();
    assert!(absent.created_panes.is_empty());
    assert!(
        serde_json::to_value(absent)
            .unwrap()
            .get("created_panes")
            .is_none()
    );
}

#[test]
fn malformed_optional_result_and_failure_cannot_become_absent() {
    let mut codec = Codec::new();
    for (slot, response) in [
        (
            2,
            Response {
                version: PROTOCOL_VERSION,
                ok: true,
                result: Some(serde_json::json!({"accepted": true}).into()),
                error: None,
                failure: None,
            },
        ),
        (
            4,
            Response {
                version: PROTOCOL_VERSION,
                ok: false,
                result: None,
                error: Some("closing".into()),
                failure: Some(RequestFailure::SessionClosing {
                    outcome: RequestOutcome::Unknown,
                }),
            },
        ),
    ] {
        let valid = codec.encode_response(&response).unwrap().to_vec();
        let (_, field) = root_field(&valid, slot);
        let wrapper = indirect(&valid, field);
        for discriminator in [1, 255] {
            let mut malformed = valid.clone();
            let (_, tag) = table_field(&malformed, wrapper, 0);
            let (entry, _) = table_field(&malformed, wrapper, 1);
            malformed[tag] = discriminator;
            malformed[entry..entry + 2].fill(0);
            assert!(decode_response(&malformed).is_err());
        }
    }
}

#[test]
fn metadata_numbers_presence_and_typed_failures_are_lossless() {
    let mut metadata = serde_json::Map::new();
    metadata.insert("null".into(), serde_json::Value::Null);
    metadata.insert("signed".into(), i64::MIN.into());
    metadata.insert("unsigned".into(), u64::MAX.into());
    metadata.insert(
        "float".into(),
        serde_json::Number::from_f64(-0.0).unwrap().into(),
    );
    metadata.insert("text".into(), "é\0日本語".into());
    metadata.insert("array".into(), serde_json::json!([false, {}, [], 1.25]));
    let metadata = serde_json::Value::Object(metadata);
    let mut codec = Codec::new();
    for result in [
        None,
        Some(Payload::Control(metadata.clone())),
        Some(Payload::Pane(PanePayload {
            metadata: metadata.clone(),
            scene: None,
        })),
        Some(Payload::Pane(PanePayload {
            metadata: metadata.clone(),
            scene: Some(Vec::new().into()),
        })),
        Some(Payload::Pane(PanePayload {
            metadata: metadata.clone(),
            scene: Some(vec![0, 255, 10].into()),
        })),
    ] {
        for outcome in [
            None,
            Some(RequestOutcome::NotDispatched),
            Some(RequestOutcome::Unknown),
        ] {
            let original = Response {
                version: PROTOCOL_VERSION,
                ok: false,
                result: result.clone(),
                error: Some(String::new()),
                failure: outcome.map(|outcome| RequestFailure::SessionClosing { outcome }),
            };
            let decoded = decode_response(codec.encode_response(&original).unwrap()).unwrap();
            assert_eq!(decoded.ok, original.ok);
            assert_eq!(decoded.error, original.error);
            assert_eq!(decoded.failure, original.failure);
            match (&original.result, &decoded.result) {
                (None, None) => {}
                (Some(Payload::Control(left)), Some(Payload::Control(right))) => {
                    assert_eq!(left, right)
                }
                (Some(Payload::Pane(left)), Some(Payload::Pane(right))) => {
                    assert_eq!(left.metadata, right.metadata);
                    assert_eq!(left.scene, right.scene);
                }
                other => panic!("payload presence/domain changed: {other:?}"),
            }
        }
    }
}

#[test]
fn duplicate_metadata_keys_and_nonfinite_numbers_are_rejected() {
    let mut builder = Builder::new();
    let null = g::NullValue::create(&mut builder);
    let null = g::ValueBody::create_null_value(&mut builder, null);
    let null = g::Value::create(&mut builder, null);
    let key = builder.create_string("duplicate");
    let entry = g::Entry::create(&mut builder, key, null);
    let entries = builder.create_vector([entry, entry]);
    let object = g::ObjectValue::create(&mut builder, entries);
    let object = g::ValueBody::create_object_value(&mut builder, object);
    let root = g::Value::create(&mut builder, object);
    let bytes = builder.finish(root, None);
    let root = g::ValueRef::read_as_root(bytes).unwrap();
    assert!(value::read_value(root, &mut Budget::new(1024), 0).is_err());
    builder.clear();
    let number = g::FloatValue::create(&mut builder, f64::NAN);
    let number = g::ValueBody::create_float_value(&mut builder, number);
    let root = g::Value::create(&mut builder, number);
    let root = g::ValueRef::read_as_root(builder.finish(root, None)).unwrap();
    assert!(value::read_value(root, &mut Budget::new(1024), 0).is_err());
}

#[test]
fn aggregate_work_depth_and_vector_allocation_are_bounded() {
    assert!(Budget::new(1024).vector(usize::MAX, 32).is_err());
    assert!(Budget::new(1024).bytes(1025).is_err());
    assert!(Budget::new(1024).node(129).is_err());
    let mut builder = Builder::new();
    let text = g::StringValue::create(&mut builder, "a".repeat(64));
    let text = g::ValueBody::create_string_value(&mut builder, text);
    let text = g::Value::create(&mut builder, text);
    let values = builder.create_vector([text; 100]);
    let array = g::ArrayValue::create(&mut builder, values);
    let array = g::ValueBody::create_array_value(&mut builder, array);
    let root = g::Value::create(&mut builder, array);
    let root = g::ValueRef::read_as_root(builder.finish(root, None)).unwrap();
    assert!(value::read_value(root, &mut Budget::new(1024), 0).is_err());
    let mut operation = Operation::Inspect;
    for _ in 0..130 {
        operation = Operation::Client {
            authority: ClientAuthority {
                client_id: String::new(),
                token: String::new(),
            },
            request: Box::new(operation),
        };
    }
    assert!(
        Codec::new()
            .encode_request(&Request::new(operation))
            .is_err()
    );
}

#[test]
fn borrowed_client_wrapper_matches_owned_operation_without_payload_clones() {
    let authority = ClientAuthority {
        client_id: "client".into(),
        token: "secret".into(),
    };
    let request = Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Input {
            view_id: "view".into(),
            data: vec![0, 255, 10],
        },
    };
    let mut codec = Codec::new();
    let decoded =
        decode_request(codec.encode_client_request(&authority, &request).unwrap()).unwrap();
    let expected = Request::new(Operation::Client {
        authority,
        request: Box::new(request),
    });
    assert_eq!(
        serde_json::to_value(decoded).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
}

#[test]
fn client_events_and_error_absence_roundtrip() {
    let event = ClientEvent {
        event: "detached".into(),
        reason: "会話 ended\0".into(),
    };
    let mut codec = Codec::new();
    assert_eq!(
        decode_client_event(codec.encode_client_event(&event).unwrap()).unwrap(),
        event
    );
    let response = Response {
        version: PROTOCOL_VERSION,
        ok: true,
        result: None,
        error: None,
        failure: None,
    };
    let decoded = decode_response(codec.encode_response(&response).unwrap()).unwrap();
    assert!(
        decoded.ok
            && decoded.result.is_none()
            && decoded.error.is_none()
            && decoded.failure.is_none()
    );
}

#[cfg(unix)]
#[test]
fn non_utf8_spawn_recovery_and_agent_socket_paths_are_raw_and_lossless() {
    use std::os::unix::ffi::OsStringExt;
    let path: std::path::PathBuf =
        std::ffi::OsString::from_vec(b"/tmp/native-\xff\0".to_vec()).into();
    assert_request(Operation::ClientActivate {
        detach_others: false,
        agent_socket: Some(path.clone()),
        widgets: false,
    });
    assert_request(Operation::PaneResume {
        pane_id: "pane".into(),
        expected: HarnessRecovery {
            kind: HarnessKind::Codex,
            conversation_id: "native-id".into(),
            cwd: path.clone(),
        },
    });
    assert_request(Operation::PaneSpawn {
        workspace_id: None,
        window_id: None,
        expected_revision: None,
        panes: vec![PaneSpawnEntry {
            reference: "raw-path".into(),
            spec: PaneSpawnSpec {
                argv: vec![],
                cwd: path.clone(),
                home: path,
                size: Size {
                    cols: 80,
                    rows: 24,
                    cell_width: 8,
                    cell_height: 16,
                },
                title: Some(String::new()),
                isolated_environment: false,
            },
        }],
        layout: None,
    });
}

#[test]
fn owned_response_scene_retains_the_receive_allocation_without_copying() {
    let response = Response {
        version: PROTOCOL_VERSION,
        ok: true,
        result: Some(Payload::Pane(PanePayload {
            metadata: serde_json::json!({"revision": u64::MAX}),
            scene: Some(vec![7u8; 1024].into()),
        })),
        error: None,
        failure: None,
    };
    let mut codec = Codec::new();
    let received = codec.encode_response(&response).unwrap().to_vec();
    let start = received.as_ptr() as usize;
    let end = start + received.len();
    let decoded = decode_response_owned(received).unwrap();
    let Some(Payload::Pane(payload)) = decoded.result else {
        panic!("wrong payload domain")
    };
    let scene = payload.scene.unwrap();
    assert_eq!(scene.as_ref(), &[7; 1024]);
    assert!((start..end).contains(&(scene.as_ptr() as usize)));
    assert!(scene.as_ptr() as usize + scene.len() <= end);
}

#[test]
fn invalid_utf8_and_empty_palette_presence_are_not_silently_normalized() {
    let mut codec = Codec::new();
    let mut bytes = codec
        .encode_client_event(&ClientEvent {
            event: "ASCII".into(),
            reason: String::new(),
        })
        .unwrap()
        .to_vec();
    let (_, field) = root_field(&bytes, 0);
    let string = field + u32::from_le_bytes(bytes[field..field + 4].try_into().unwrap()) as usize;
    bytes[string + 4] = 255;
    assert!(decode_client_event(&bytes).is_err());
    for palette in [None, Some(vec![]), Some(vec![[1, 2, 3]])] {
        assert_request(Operation::Pane {
            pane_id: String::new(),
            request: PaneRequest::Colors {
                view_id: String::new(),
                foreground: None,
                background: Some([0; 3]),
                cursor: None,
                palette,
                ansi: None,
                observed_ansi: None,
            },
        });
    }
}

#[test]
fn ansi_override_does_not_require_an_observed_palette() {
    let json = serde_json::json!({
        "op": "colors",
        "view_id": "view",
        "foreground": [0, 0, 0],
        "background": [255, 255, 255],
        "cursor": null,
        "palette": null
    });
    let request: PaneRequest = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&request).unwrap(), json);
    let PaneRequest::Colors {
        ansi: None,
        observed_ansi: None,
        ..
    } = request
    else {
        panic!("no ANSI override was sent");
    };

    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request: PaneRequest::Colors {
            view_id: "view".into(),
            foreground: Some([0; 3]),
            background: None,
            cursor: None,
            palette: None,
            ansi: Some(std::array::from_fn(|index| [index as u8, 127, 255])),
            observed_ansi: None,
        },
    });
}

#[test]
fn omitted_defaults_and_independent_ansi_observations_round_trip() {
    let observed_ansi = std::array::from_fn::<_, 16, _>(|index| [0, index as u8, 127]);
    let json = serde_json::json!({
        "op": "colors",
        "view_id": "view",
        "cursor": null,
        "palette": null,
        "observed_ansi": observed_ansi,
    });
    let request: PaneRequest = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&request).unwrap(), json);
    let PaneRequest::Colors {
        foreground: None,
        background: None,
        ansi: None,
        observed_ansi: Some(decoded),
        ..
    } = &request
    else {
        panic!("only observed ANSI colors were sent");
    };
    assert_eq!(*decoded, observed_ansi);
    assert_request(Operation::Pane {
        pane_id: "pane".into(),
        request,
    });
}

#[test]
fn native_ansi_palettes_reject_invalid_vector_lengths() {
    let rgb = g::Rgb { r: 1, g: 2, b: 3 };
    for observed in [false, true] {
        for length in [0, 15, 17] {
            let mut builder = Builder::new();
            let pane_id = builder.create_string("pane");
            let view_id = builder.create_string("view");
            let vector = builder.create_vector(&[rgb; 17][..length]);
            let colors = g::PaneRequestColors::create(
                &mut builder,
                view_id,
                Some(rgb),
                Some(rgb),
                None::<g::Rgb>,
                None::<planus::Offset<g::OptionalPalette>>,
                (!observed).then_some(vector),
                observed.then_some(vector),
            );
            let pane_request = g::PaneRequest::create_pane_request_colors(&mut builder, colors);
            let pane = g::OperationPane::create(&mut builder, pane_id, pane_request);
            let operation = g::Operation::create_operation_pane(&mut builder, pane);
            let root = g::Request::create(
                &mut builder,
                PROTOCOL_VERSION,
                operation,
                false,
                false,
                false,
            );
            let bytes = builder.finish(root, None);
            assert_eq!(
                decode_request(bytes).unwrap_err().to_string(),
                if observed {
                    "Observed ANSI palette must contain 16 colors"
                } else {
                    "ANSI override must contain 16 colors"
                },
            );
        }
    }
}

#[test]
fn snapshot_reports_color_support_even_without_application_overrides() {
    let mut snapshot: PaneSnapshot = serde_json::from_value(serde_json::json!({
        "pane_id": "pane",
        "revision": 1,
        "snapshot_revision": 1,
        "image_refs": [],
        "resource_protocol": 1,
        "lifecycle": "running",
        "program_status": [],
        "events": [],
        "event_sequence": 0,
        "lease_generation": 0,
        "views": [],
        "clipboard_pending": false,
        "capabilities": {
            "sixel": false,
            "normalized_frames": true,
            "clipboard_timeout_ms": 0,
            "view_timeout_ms": 0,
            "poll_wait_max_ms": 0,
            "row_deltas": false,
            "scene_encodings": [],
        },
    }))
    .unwrap();
    assert_eq!(snapshot.color_overrides, None);
    assert!(
        serde_json::to_value(&snapshot)
            .unwrap()
            .get("color_overrides")
            .is_none()
    );

    let mut codec = Codec::new();
    for color_overrides in [
        PaneColorOverrides::default(),
        PaneColorOverrides {
            foreground: true,
            background: false,
            ansi_mask: 0x8001,
        },
    ] {
        snapshot.color_overrides = Some(color_overrides);
        let response = Response {
            version: PROTOCOL_VERSION,
            ok: true,
            result: Some(Payload::Pane(PanePayload {
                metadata: serde_json::to_value(&snapshot).unwrap(),
                scene: None,
            })),
            error: None,
            failure: None,
        };
        let decoded = decode_response(codec.encode_response(&response).unwrap()).unwrap();
        let Some(Payload::Pane(payload)) = decoded.result else {
            panic!("wrong payload domain");
        };
        let metadata: PaneSnapshot = serde_json::from_value(payload.metadata).unwrap();
        assert_eq!(metadata.color_overrides, Some(color_overrides));
    }
}

#[test]
fn compact_control_and_agent_options_preserve_absence_zero_and_expansion() {
    assert_request(Operation::ControlInspect {
        query: control::InspectQuery::default(),
    });
    assert_request(Operation::ControlPaneRead {
        pane_id: "pane".into(),
        query: control::TerminalReadQuery::default(),
    });
    for value in [0, 1, usize::MAX] {
        assert_request(Operation::ControlInspect {
            query: control::InspectQuery {
                workspace_id: Some("workspace\0日本語".into()),
                window_id: Some("window".into()),
                pane_id: Some("pane".into()),
                detail: true,
                include_retired: true,
                after: Some("cursor".into()),
                limit: Some(value),
            },
        });
        assert_request(Operation::ControlPaneRead {
            pane_id: "pane".into(),
            query: control::TerminalReadQuery {
                text: false,
                tail_rows: Some(value),
                offset: Some(value),
                max_bytes: Some(value),
                expected_revision: Some(value as u64),
            },
        });
    }
    for request in [
        AgentRequest::Control {
            request: Box::new(Operation::ControlInspect {
                query: control::InspectQuery::default(),
            }),
            scope: AgentScope::Workspace,
            reply: control::ControlReply::Receipt,
        },
        AgentRequest::DiscoverAgents {
            scope: AgentScope::Workspace,
            detail: false,
            launch_id: None,
            pane_id: None,
            after: None,
            limit: None,
        },
    ] {
        assert_request(Operation::Agent {
            launch_id: "launch".into(),
            token: "secret".into(),
            guard: None,
            request,
        });
    }
    for source in [
        ConversationSource::ClaudeHook,
        ConversationSource::OmpExtension,
        ConversationSource::CodexStart,
        ConversationSource::CodexResume,
        ConversationSource::CodexFork,
        ConversationSource::AgyMcp,
    ] {
        assert_request(Operation::HarnessEvent {
            launch_id: "launch".into(),
            token: "secret".into(),
            event: CaptureEvent::PromptSubmitted {
                conversation_id: "conversation\0日本語".into(),
                source,
            },
        });
    }
}

#[test]
fn previous_family_is_rejected_before_body_traversal_or_allocation_charge() {
    let mut codec = Codec::new();
    let previous_family = PROTOCOL_VERSION - 1;
    let mut bytes = codec
        .encode_request(&Request::new(Operation::Shutdown))
        .unwrap()
        .to_vec();
    let (_, version) = root_field(&bytes, 0);
    bytes[version..version + 4].copy_from_slice(&previous_family.to_le_bytes());
    let (_, tag) = root_field(&bytes, 1);
    bytes[tag] = 255;
    let mut charge = 0;
    let result = decode_request_charged(&bytes, &mut |bytes| {
        charge += bytes;
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(charge, 0);
    assert!(
        codec
            .encode_request(&Request {
                version: previous_family,
                operation: Operation::Shutdown
            })
            .is_err()
    );
    let response = Response {
        version: PROTOCOL_VERSION,
        ok: false,
        result: None,
        error: Some("old family".into()),
        failure: None,
    };
    let mut bytes = codec.encode_response(&response).unwrap().to_vec();
    let (_, version) = root_field(&bytes, 0);
    bytes[version..version + 4].copy_from_slice(&previous_family.to_le_bytes());
    assert!(decode_response(&bytes).is_err());
}

#[test]
fn compact_query_and_ack_required_fields_cannot_disappear() {
    let mut codec = Codec::new();
    for (operation, slot) in [
        (
            Operation::ControlInspect {
                query: control::InspectQuery::default(),
            },
            0,
        ),
        (
            Operation::ControlPaneRead {
                pane_id: "pane".into(),
                query: control::TerminalReadQuery::default(),
            },
            1,
        ),
    ] {
        let mut bytes = codec
            .encode_request(&Request::new(operation))
            .unwrap()
            .to_vec();
        let (_, field) = root_field(&bytes, 2);
        let table = indirect(&bytes, field);
        let (entry, _) = table_field(&bytes, table, slot);
        bytes[entry..entry + 2].fill(0);
        assert!(decode_request(&bytes).is_err());
    }
    let mut bytes = codec
        .encode_request(&Request::new(Operation::Agent {
            launch_id: "launch".into(),
            token: "secret".into(),
            guard: None,
            request: AgentRequest::ChannelAck {
                channel_id: crate::channels::ChannelId("channel".into()),
                message_id: crate::channels::MessageId("processed".into()),
            },
        }))
        .unwrap()
        .to_vec();
    let (_, field) = root_field(&bytes, 2);
    let operation = indirect(&bytes, field);
    let (_, field) = table_field(&bytes, operation, 3);
    let request = indirect(&bytes, field);
    let (entry, _) = table_field(&bytes, request, 1);
    bytes[entry..entry + 2].fill(0);
    assert!(decode_request(&bytes).is_err());
}

#[test]
fn compact_reply_and_agent_scope_unknown_values_fail_closed() {
    let mut codec = Codec::new();
    for (request, slot) in [
        (
            AgentRequest::Control {
                request: Box::new(Operation::Inspect),
                scope: AgentScope::All,
                reply: control::ControlReply::Full,
            },
            3,
        ),
        (
            AgentRequest::DiscoverAgents {
                scope: AgentScope::All,
                detail: false,
                launch_id: None,
                pane_id: None,
                after: None,
                limit: None,
            },
            0,
        ),
    ] {
        let mut bytes = codec
            .encode_request(&Request::new(Operation::Agent {
                launch_id: "launch".into(),
                token: "secret".into(),
                guard: None,
                request,
            }))
            .unwrap()
            .to_vec();
        let (_, field) = root_field(&bytes, 2);
        let operation = indirect(&bytes, field);
        let (_, field) = table_field(&bytes, operation, 3);
        let request = indirect(&bytes, field);
        let (_, field) = table_field(&bytes, request, slot);
        bytes[field] = 255;
        assert!(decode_request(&bytes).is_err());
    }
}

#[test]
fn typed_busy_failure_roundtrips_exact_target_without_registry() {
    let original = Response {
        version: PROTOCOL_VERSION,
        ok: false,
        result: None,
        error: Some("reserved target".into()),
        failure: Some(RequestFailure::Busy {
            target_id: "window\0日本語".into(),
        }),
    };
    let mut codec = Codec::new();
    let decoded = decode_response(codec.encode_response(&original).unwrap()).unwrap();
    assert_eq!(decoded.failure, original.failure);
    assert!(decoded.result.is_none());
}

#[test]
fn managed_launch_refusal_roundtrips_exact_reason() {
    for reason in [
        crate::ManagedLaunchRejection::HarnessUnavailable,
        crate::ManagedLaunchRejection::WorkspaceChanged,
        crate::ManagedLaunchRejection::NotStarted,
    ] {
        let response = Response {
            version: PROTOCOL_VERSION,
            ok: false,
            result: None,
            error: Some("the agent was not started".into()),
            failure: Some(RequestFailure::ManagedLaunchRejected { reason }),
        };
        let mut codec = Codec::new();
        let reply = decode_response(codec.encode_response(&response).unwrap()).unwrap();
        assert_eq!(reply.failure, response.failure);
    }
}

#[test]
fn managed_launch_requires_an_explicit_harness() {
    for kind in HarnessKind::MANAGED {
        assert_request(Operation::ManagedWindowCreate {
            workspace_id: "workspace".into(),
            expected_revision: u64::MAX,
            kind,
            size: Size {
                cols: 91,
                rows: 31,
                cell_width: 9,
                cell_height: 18,
            },
        });
    }
    assert_request(Operation::ManagedHarnesses);
    let mut builder = planus::Builder::new();
    let size = g::Size::create(&mut builder, 80, 24, 8, 16);
    let launch = g::OperationManagedWindowCreate::create(
        &mut builder,
        "workspace",
        1,
        None::<g::HarnessKind>,
        size,
    );
    let operation = g::Operation::create_operation_managed_window_create(&mut builder, launch);
    let root = g::Request::create(
        &mut builder,
        PROTOCOL_VERSION,
        operation,
        false,
        false,
        false,
    );
    let error = decode_request(builder.finish(root, None)).unwrap_err();
    assert!(error.to_string().contains("omits its harness"), "{error:#}");
}

#[test]
fn managed_catalog_skips_families_from_newer_hosts() {
    let decode = |value| serde_json::from_value::<crate::ManagedHarnessCatalog>(value);
    let catalog = decode(serde_json::json!({
        "managed_harnesses": ["claude", "future", "omp"]
    }))
    .unwrap();
    assert_eq!(
        catalog.managed_harnesses,
        [HarnessKind::Claude, HarnessKind::Omp]
    );
    for invalid in [
        serde_json::json!({}),
        serde_json::json!({"managed_harnesses": ["omp", "claude", "omp"]}),
        serde_json::json!({"managed_harnesses": ["claude", "aider"]}),
    ] {
        assert!(decode(invalid).is_err());
    }
}

#[test]
fn native_authority_refusal_roundtrips_exact_reason() {
    for reason in [
        crate::RequestAuthorityLoss::AttachmentRetired,
        crate::RequestAuthorityLoss::SessionIdentityMismatch,
    ] {
        let response = Response {
            version: PROTOCOL_VERSION,
            ok: false,
            result: None,
            error: Some("refused before application dispatch".into()),
            failure: Some(RequestFailure::AuthorityChanged { reason }),
        };
        let mut codec = Codec::new();
        let reply = decode_response(codec.encode_response(&response).unwrap()).unwrap();
        assert_eq!(reply.failure, response.failure);
        assert!(reply.result.is_none());
    }
}

#[test]
fn native_binding_fences_roundtrip_exact_root_generation_and_context() {
    for source in [
        ConversationSource::ClaudeHook,
        ConversationSource::OmpExtension,
        ConversationSource::CodexStart,
        ConversationSource::CodexResume,
        ConversationSource::CodexFork,
        ConversationSource::AgyMcp,
        ConversationSource::OpencodePlugin,
        ConversationSource::PiExtension,
    ] {
        for generation in [0, 1, u64::MAX] {
            let conversation = NativeConversation {
                id: "native-root\0日本語".into(),
                source,
                generation,
            };
            for context_id in [conversation.id.as_str(), "native-child\0🦀"] {
                assert_request(Operation::Agent {
                    launch_id: "launch".into(),
                    token: "secret".into(),
                    guard: Some(AgentBindingGuard {
                        conversation: conversation.clone(),
                        context_id: context_id.into(),
                    }),
                    request: AgentRequest::Whoami { detail: true },
                });
                assert_request(Operation::HarnessEvent {
                    launch_id: "launch".into(),
                    token: "secret".into(),
                    event: CaptureEvent::NativeContext {
                        conversation: conversation.clone(),
                        context_id: context_id.into(),
                    },
                });
            }
            assert_request(Operation::HarnessEvent {
                launch_id: "launch".into(),
                token: "secret".into(),
                event: CaptureEvent::Unbind {
                    conversation: Some(conversation),
                    expected_revision: generation,
                },
            });
        }
    }
}

#[test]
fn native_binding_guard_presence_and_required_identity_fail_closed() {
    let unguarded = serde_json::json!({
        "version": PROTOCOL_VERSION,
        "op": "agent",
        "launch_id": "launch",
        "token": "secret",
        "request": { "method": "whoami", "detail": false },
    });
    let request: Request = serde_json::from_value(unguarded.clone()).unwrap();
    assert!(matches!(
        &request.operation,
        Operation::Agent { guard: None, .. }
    ));
    assert_eq!(serde_json::to_value(request).unwrap(), unguarded);

    let operation = Operation::Agent {
        launch_id: "launch".into(),
        token: "secret".into(),
        guard: Some(AgentBindingGuard {
            conversation: NativeConversation {
                id: "native-root".into(),
                source: ConversationSource::OpencodePlugin,
                generation: 17,
            },
            context_id: "native-child".into(),
        }),
        request: AgentRequest::Whoami { detail: false },
    };
    let mut codec = Codec::new();
    let bytes = codec.encode_request(&Request::new(operation)).unwrap();
    let (_, field) = root_field(bytes, 2);
    let operation = indirect(bytes, field);
    let (_, field) = table_field(bytes, operation, 4);
    let guard = indirect(bytes, field);
    for slot in [0, 1] {
        let mut missing = bytes.to_vec();
        let (entry, _) = table_field(&missing, guard, slot);
        missing[entry..entry + 2].fill(0);
        assert!(decode_request(&missing).is_err());
    }
    let (_, field) = table_field(bytes, guard, 0);
    let conversation = indirect(bytes, field);
    let mut missing = bytes.to_vec();
    let (entry, _) = table_field(&missing, conversation, 0);
    missing[entry..entry + 2].fill(0);
    assert!(decode_request(&missing).is_err());
}

#[test]
fn conditional_capture_revisions_preserve_zero_and_unbound_snapshots() {
    let event = |event| Operation::HarnessEvent {
        launch_id: "launch".into(),
        token: "secret".into(),
        event,
    };
    for expected_revision in [None, Some(0), Some(1), Some(u64::MAX)] {
        let bind = CaptureEvent::Bind {
            conversation_id: "native-root".into(),
            source: ConversationSource::OpencodePlugin,
            expected_revision,
        };
        let json = serde_json::to_value(&bind).unwrap();
        assert_eq!(
            json.get("expected_revision"),
            expected_revision.map(serde_json::Value::from).as_ref()
        );
        assert_request(event(bind));
    }
    for expected_revision in [0, 1, u64::MAX] {
        for conversation in [
            None,
            Some(NativeConversation {
                id: "native-root".into(),
                source: ConversationSource::OpencodePlugin,
                generation: expected_revision,
            }),
        ] {
            assert_request(event(CaptureEvent::Unbind {
                conversation,
                expected_revision,
            }));
        }
    }
    let legacy_bind: CaptureEvent = serde_json::from_value(serde_json::json!({
        "kind": "bind",
        "conversation_id": "native-root",
        "source": "claude_hook",
    }))
    .unwrap();
    assert!(matches!(
        legacy_bind,
        CaptureEvent::Bind {
            expected_revision: None,
            ..
        }
    ));
}

#[test]
fn native_model_observation_keeps_selector_kind_and_withdrawal() {
    for model in [
        Some(HarnessModel {
            kind: HarnessModelKind::Selected,
            id: "auto".into(),
            provider: Some("github-copilot".into()),
            label: Some("Auto".into()),
        }),
        Some(HarnessModel {
            kind: HarnessModelKind::LastUsed,
            id: "serving-native-model".into(),
            provider: None,
            label: None,
        }),
        None,
    ] {
        assert_request(Operation::HarnessEvent {
            launch_id: "launch".into(),
            token: "secret".into(),
            event: CaptureEvent::Model {
                conversation: NativeConversation {
                    id: "native-root".into(),
                    source: ConversationSource::OpencodePlugin,
                    generation: 3,
                },
                context_id: "native-root".into(),
                model,
            },
        });
    }
}

#[test]
fn unbind_requires_explicit_revision_in_json_and_native_wire() {
    assert!(
        serde_json::from_value::<CaptureEvent>(serde_json::json!({
            "kind": "unbind",
            "conversation": null,
        }))
        .is_err()
    );
    for expected_revision in [0, 1, u64::MAX] {
        let request = Request::new(Operation::HarnessEvent {
            launch_id: "launch".into(),
            token: "secret".into(),
            event: CaptureEvent::Unbind {
                conversation: None,
                expected_revision,
            },
        });
        let mut codec = Codec::new();
        let bytes = codec.encode_request(&request).unwrap();
        let (_, field) = root_field(bytes, 2);
        let operation = indirect(bytes, field);
        let (_, field) = table_field(bytes, operation, 3);
        let unbind = indirect(bytes, field);
        let (entry, field) = table_field(bytes, unbind, 1);
        let mut missing = bytes.to_vec();
        missing[entry..entry + 2].fill(0);
        assert!(decode_request(&missing).is_err());
        let mut absent = bytes.to_vec();
        absent[field] = 0;
        assert!(decode_request(&absent).is_err());
    }
}

#[test]
fn native_binding_snapshot_reports_unbound_revision_explicitly() {
    let snapshot = NativeBindingSnapshot {
        revision: 0,
        conversation: None,
    };
    assert_eq!(
        serde_json::to_value(&snapshot).unwrap(),
        serde_json::json!({"revision": 0, "conversation": null})
    );
    let unbind: CaptureEvent = serde_json::from_value(serde_json::json!({
        "kind": "unbind",
        "conversation": null,
        "expected_revision": snapshot.revision,
    }))
    .unwrap();
    assert_eq!(
        unbind,
        CaptureEvent::Unbind {
            conversation: snapshot.conversation,
            expected_revision: snapshot.revision,
        }
    );
}
