use super::{
    CatalogRead, ChannelAccessLost, ChannelAuthority, ChannelClaim, ChannelEngine,
    ChannelRecipient, ChannelWakeAccess, MAX_SUBSCRIBERS, WorkspaceParticipant,
    store::{MAX_ARCHIVE_CANDIDATES, MAX_STAGED_BYTES, MAX_STAGING_RECLAIM},
};
use anyhow::{Result, ensure};
use bkpr_protocol::channels::*;
use std::{
    cell::Cell,
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

#[path = "event_tests.rs"]
mod event_tests;

#[path = "file_tests.rs"]
mod file_tests;

#[path = "role_tests.rs"]
mod role_tests;

const WORKSPACE: &str = "workspace-one";
const OTHER_WORKSPACE: &str = "workspace-two";

struct Fixture {
    root: tempfile::TempDir,
    engine: ChannelEngine,
    user: Participant,
    a: Participant,
    b: Participant,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let engine = ChannelEngine::new(root.path().to_owned());
        let participant = |id: &str, kind| Participant {
            id: ParticipantId(id.into()),
            kind,
            display_name: if kind == ParticipantKind::Agent {
                "Coordinator"
            } else {
                "User"
            }
            .into(),
        };
        Self {
            root,
            engine,
            user: participant("session-user", ParticipantKind::User),
            a: participant("participant-a", ParticipantKind::Agent),
            b: participant("participant-b", ParticipantKind::Agent),
        }
    }

    fn reopen(mut self) -> Self {
        self.engine = ChannelEngine::new(self.root.path().to_owned());
        self
    }

    fn staged_bytes(&self) -> u64 {
        let (tracked, actual) = self
            .engine
            .with_store(|store| {
                Ok(store.connection.query_row(
                    "SELECT unposted_bytes,(SELECT COALESCE(sum(length(a.bytes)),0)
                     FROM staged_attachments s JOIN attachments a ON a.id=s.id)
                     FROM attachment_budget WHERE singleton=1",
                    [],
                    |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u64>(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(tracked, actual);
        tracked
    }

    fn reply_ack_receipt_count(&self) -> u64 {
        self.engine
            .with_store(|store| {
                Ok(store.connection.query_row(
                    "SELECT count(*) FROM post_reply_acks",
                    [],
                    |row| row.get(0),
                )?)
            })
            .unwrap()
    }

    fn authority(&self, actor: &Participant, workspace: &str) -> Result<ChannelAuthority> {
        ensure!(
            workspace == WORKSPACE || actor.kind == ParticipantKind::User,
            ChannelAccessLost
        );
        let participants = if workspace == WORKSPACE {
            vec![
                WorkspaceParticipant {
                    actor: self.user.clone(),
                    launch_id: None,
                    binding_revision: 0,
                    model: None,
                },
                WorkspaceParticipant {
                    actor: self.a.clone(),
                    launch_id: Some("launch-a".into()),
                    binding_revision: 1,
                    model: None,
                },
                WorkspaceParticipant {
                    actor: self.b.clone(),
                    launch_id: Some("launch-b".into()),
                    binding_revision: 1,
                    model: None,
                },
            ]
        } else {
            Vec::new()
        };
        Ok(ChannelAuthority {
            author_harness: None,
            author_model: None,
            actor: actor.clone(),
            launch_id: match actor.id.as_ref() {
                "participant-a" => Some("launch-a".into()),
                "participant-b" => Some("launch-b".into()),
                _ => None,
            },
            writable: true,
            workspace_open: true,
            workspace_name: Some(workspace.to_owned()),
            participants,
        })
    }

    fn as_actor(&self, actor: &Participant, request: ChannelRequest) -> Result<ChannelResponse> {
        self.engine.request(
            request,
            |workspace| self.authority(actor, workspace),
            |_| true,
            || false,
        )
    }

    fn request(&self, request: ChannelRequest) -> Result<ChannelResponse> {
        self.as_actor(&self.user, request)
    }

    fn create(
        &self,
        actor: &Participant,
        workspace: &str,
        membership: MembershipMode,
        members: Vec<ParticipantId>,
        settings: ChannelSettings,
    ) -> ChannelId {
        let ChannelResponse::Channel { channel } = self
            .as_actor(
                actor,
                ChannelRequest::Create {
                    workspace_id: workspace.into(),
                    name: "ordinary".into(),
                    membership,
                    members,
                    settings,
                },
            )
            .unwrap()
        else {
            panic!("create reply")
        };
        channel.id
    }

    fn wide(&self, settings: ChannelSettings) -> ChannelId {
        self.create(
            &self.user,
            WORKSPACE,
            MembershipMode::WorkspaceWide,
            Vec::new(),
            settings,
        )
    }

    fn list(&self, actor: &Participant) -> Vec<ChannelSummary> {
        let ChannelResponse::Listed {
            channels,
            next_after: None,
        } = self
            .as_actor(
                actor,
                ChannelRequest::List {
                    workspace_id: WORKSPACE.into(),
                    after: None,
                    limit: MAX_PAGE_LIMIT,
                },
            )
            .unwrap()
        else {
            panic!("list reply")
        };
        channels
    }

    fn sql(&self, sql: &str) {
        self.engine
            .with_store(|store| Ok(store.connection.execute_batch(sql)?))
            .unwrap();
    }

    fn drop_role_schema(&self) {
        self.sql(
            "DROP TABLE role_threads;
             ALTER TABLE catalog_events DROP COLUMN role_archive;
             DROP TABLE post_reply_acks;",
        );
    }

    fn drop_ordered_wake_schema(&self) {
        self.drop_role_schema();
        self.sql(
            "DROP INDEX pending_launch_enqueue;
             DROP INDEX pending_channel_sequence;
             DROP INDEX wake_batch_membership;
             DROP INDEX active_batch_launch;
             DROP INDEX unsettled_batch_deadline;
             ALTER TABLE channel_batches DROP COLUMN revoked;
             ALTER TABLE notification_work DROP COLUMN enqueue_ordinal;
             ALTER TABLE notification_work DROP COLUMN channel_sequence;",
        );
    }

    fn drop_delivery_receipt_schema(&self) {
        self.sql(
            "ALTER TABLE notification_work DROP COLUMN read_at;
             ALTER TABLE notification_work DROP COLUMN acknowledged_at;",
        );
    }

    fn drop_wake_schema(&self) {
        self.drop_ordered_wake_schema();
        self.drop_delivery_receipt_schema();
        self.sql(
            "DROP INDEX claimed_wake_items;
             ALTER TABLE notification_work DROP COLUMN batch_id;
             ALTER TABLE notification_work DROP COLUMN binding_revision;
             DROP TABLE channel_batches;",
        );
    }

    fn restore_legacy_wake_indexes(&self) {
        self.drop_ordered_wake_schema();
        self.drop_delivery_receipt_schema();
        self.sql(
            "CREATE UNIQUE INDEX active_batch_launch ON channel_batches(launch_id) WHERE outcome IS NULL;
             CREATE INDEX pending_launch_wakes ON notification_work(launch_id,binding_revision,channel_id)
                 WHERE pending=1 AND launch_id IS NOT NULL;",
        );
    }

    fn work(&self, message: &MessageId) -> Vec<(String, Option<String>, bool, bool)> {
        self.engine.with_store(|store| {
            let mut query = store.connection.prepare(
                "SELECT participant_id,launch_id,addressed,pending FROM notification_work WHERE message_id=?1 ORDER BY participant_id",
            )?;
            Ok(query.query_map([message.as_ref()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<_>>()?)
        }).unwrap()
    }

    fn wake_claim<'a>(&'a self, batch_id: &'a str, generation: u64) -> ChannelClaim<'a> {
        ChannelClaim {
            recipient: ChannelRecipient {
                launch: "launch-a",
                binding: 1,
                participant: self.a.id.as_ref(),
            },
            batch_id,
            receiver_id: "receiver",
            generation,
            deadline: u64::MAX / 2,
        }
    }

    fn claim(&self, claim: &ChannelClaim<'_>) -> Option<ChannelWake> {
        self.engine
            .with_store(|store| {
                store.claim_wakes(
                    claim,
                    None,
                    &|workspace| self.authority(&self.a, workspace),
                    || Ok(()),
                )
            })
            .unwrap()
    }

    fn wake_current(&self, claim: &ChannelClaim<'_>) -> bool {
        self.engine
            .with_store(|store| {
                store.channel_wake_current(claim, 1, None, &|workspace| {
                    self.authority(&self.a, workspace)
                })
            })
            .unwrap()
    }

    fn settle(
        &self,
        claim: &ChannelClaim<'_>,
        outcome: &str,
        reason: Option<&str>,
        recheck: impl FnOnce() -> Result<()>,
    ) -> Result<bool> {
        self.engine.with_store(|store| {
            store.settle_channel_wake(
                claim.recipient.launch,
                claim.receiver_id,
                claim.batch_id,
                claim.generation,
                outcome,
                reason,
                recheck,
            )
        })
    }

    fn wake_record(&self, batch_id: &str) -> (bool, Option<String>, Option<String>) {
        self.engine
            .with_store(|store| {
                Ok(store.connection.query_row(
                    "SELECT revoked,outcome,reason FROM channel_batches WHERE id=?1",
                    [batch_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?)
            })
            .unwrap()
    }

    fn wake_lookup(
        &self,
        claim: &ChannelClaim<'_>,
        maximum: Option<usize>,
    ) -> Result<serde_json::Value> {
        self.engine.with_store(|store| {
            store.channel_wake_lookup(
                claim.recipient,
                claim.batch_id.to_owned(),
                maximum,
                None,
                None,
                ChannelWakeAccess {
                    admit: &|workspace| self.authority(&self.a, workspace),
                    author_mention: &|workspace, author| {
                        let authority = self.authority(&self.a, workspace)?;
                        Ok(authority.participants.iter().find_map(|entry| {
                            if &entry.actor.id != author {
                                return None;
                            }
                            let launch = entry.launch_id.as_deref()?;
                            Some(super::agent_mention_id(launch, entry.binding_revision))
                        }))
                    },
                    connected: &|| true,
                },
            )
        })
    }
}

fn quiet() -> ChannelSettings {
    ChannelSettings {
        user_wake: WakePolicy::None,
        agent_wake: WakePolicy::None,
        ..ChannelSettings::default()
    }
}

fn waking() -> ChannelSettings {
    ChannelSettings {
        user_wake: WakePolicy::All,
        ..quiet()
    }
}

fn post(key: &str) -> ChannelPost {
    ChannelPost {
        attachment_spans: Vec::new(),
        idempotency_key: key.into(),
        text: "a post quoting @Coordinator".into(),
        intent: PostIntent::Note,
        mentions: Vec::new(),
        mention_spans: Vec::new(),
        reply_to: None,
        attachments: Vec::new(),
        source: None,
        acknowledge_reply: false,
        questions: Vec::new(),
    }
}

fn send(channel: &ChannelId, post: ChannelPost) -> ChannelRequest {
    ChannelRequest::Post {
        channel_id: channel.clone(),
        post,
    }
}

fn send_user(
    channel: &ChannelId,
    post: ChannelPost,
    bindings: Vec<ChannelMentionBinding>,
) -> ChannelRequest {
    ChannelRequest::PostUser {
        channel_id: channel.clone(),
        post,
        bindings,
    }
}

fn posted(response: ChannelResponse) -> MessageSummary {
    let ChannelResponse::Posted { message, .. } = response else {
        panic!("post reply")
    };
    message
}

fn messages(channel: &ChannelId, before: Option<u64>, limit: u16) -> ChannelRequest {
    ChannelRequest::History {
        supports_attachment_spans: false,
        supports_events: false,
        supports_questions: false,
        supports_file_attachments: true,
        channel_id: channel.clone(),
        before,
        after: None,
        limit,
    }
}

#[test]
fn author_harness_is_committed_with_its_post_without_changing_the_legacy_store() {
    use bkpr_protocol::HarnessKind;

    let f = Fixture::new();
    let channel = f.wide(quiet());
    let version = |fixture: &Fixture| {
        fixture
            .engine
            .with_store(|store| {
                Ok(store
                    .connection
                    .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?)
            })
            .unwrap()
    };
    let before = version(&f);
    let unknown = posted(
        f.as_actor(&f.b, send(&channel, post("historical")))
            .unwrap(),
    );
    let human = posted(f.request(send(&channel, post("human"))).unwrap());
    let request = send(&channel, post("attributed"));
    let original = std::sync::Arc::new(bkpr_protocol::HarnessModel {
        kind: bkpr_protocol::HarnessModelKind::Selected,
        id: "original".into(),
        provider: None,
        label: None,
    });
    let post_as = |kind| {
        f.engine.request(
            request.clone(),
            |workspace| {
                let mut authority = f.authority(&f.a, workspace)?;
                authority.author_harness = Some(kind);
                authority.author_model = (kind == HarnessKind::Claude).then(|| original.clone());
                Ok(authority)
            },
            |_| true,
            || false,
        )
    };
    let attributed = posted(post_as(HarnessKind::Claude).unwrap());
    assert_eq!(posted(post_as(HarnessKind::Omp).unwrap()), attributed);
    let f = f.reopen();
    assert_eq!(version(&f), before);
    f.engine
        .with_store(|store| {
            let old_summary: String = store.connection.query_row(
                "SELECT summary FROM posts WHERE id=?1",
                [attributed.id.as_ref()],
                |row| row.get(0),
            )?;
            assert_eq!(
                serde_json::from_str::<MessageSummary>(&old_summary)?,
                attributed
            );
            Ok(())
        })
        .unwrap();

    let ChannelResponse::History {
        messages: history, ..
    } = f.request(messages(&channel, None, 10)).unwrap()
    else {
        panic!("channel history");
    };
    assert_eq!(
        history
            .iter()
            .map(|post| (
                &post.message,
                post.author_harness,
                post.author_model.as_ref()
            ))
            .collect::<Vec<_>>(),
        [
            (&unknown, None, None),
            (&human, None, None),
            (&attributed, Some(HarnessKind::Claude), Some(&original))
        ]
    );
    let ChannelResponse::Message { message } = f
        .request(ChannelRequest::Read {
            channel_id: channel,
            message_id: attributed.id.clone(),
            supports_attachment_spans: false,
            supports_events: true,
            supports_questions: false,
            supports_file_attachments: true,
        })
        .unwrap()
    else {
        panic!("exact post");
    };
    assert_eq!(message.message, attributed);
    assert_eq!(message.author_harness, Some(HarnessKind::Claude));
    assert_eq!(message.author_model, Some(original));
}

#[test]
fn positioned_attachment_upgrades_v21_and_projects_only_to_opted_in_readers() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let old_text = "retained plain 東京";
    let old_request = send(
        &channel,
        ChannelPost {
            text: old_text.into(),
            ..post("before-spans")
        },
    );
    let old_receipt = f.as_actor(&f.a, old_request.clone()).unwrap();
    let old = posted(old_receipt.clone());
    f.engine
        .with_store(|store| {
            store
                .connection
                .execute_batch("DROP TABLE post_attachment_spans; PRAGMA user_version=21;")?;
            Ok(())
        })
        .unwrap();
    let f = f.reopen();
    assert_eq!(f.as_actor(&f.a, old_request).unwrap(), old_receipt);
    let ChannelResponse::Message { message } = f
        .request(ChannelRequest::Read {
            channel_id: channel.clone(),
            message_id: old.id,
            supports_file_attachments: true,
            supports_attachment_spans: false,
            supports_events: false,
            supports_questions: false,
        })
        .unwrap()
    else {
        panic!("legacy exact read")
    };
    assert_eq!(message.text, old_text);
    assert!(message.attachment_spans.is_empty());

    let attachment = uploaded(f.as_actor(&f.a, upload(&channel, png())).unwrap());
    let mut body = post("positioned");
    body.text = "東京 [Image 1] explicitly, [Image 1] plain".into();
    body.attachments.push(attachment.id.clone());
    let start = "東京 ".len() as u32;
    body.attachment_spans.push(ChannelAttachmentSpan {
        start,
        end: start + "[Image 1]".len() as u32,
        attachment_id: attachment.id,
    });
    let mut wrong_kind = body.clone();
    wrong_kind.text = body.text.replacen("[Image 1]", "[File 1]", 1);
    wrong_kind.attachment_spans[0].end -= 1;
    let error = f.as_actor(&f.a, send(&channel, wrong_kind)).unwrap_err();
    assert!(error.to_string().contains("stored file kind"));
    let receipt = f.as_actor(&f.a, send(&channel, body.clone())).unwrap();
    let message_id = posted(receipt.clone()).id;
    let f = f.reopen();
    assert_eq!(
        f.as_actor(&f.a, send(&channel, body.clone())).unwrap(),
        receipt
    );

    let mut offset = 0;
    let mut reassembled = String::new();
    let mut found = false;
    loop {
        let page = f
            .engine
            .with_store(|store| {
                store.compact_message(
                    ChannelRequest::Read {
                        channel_id: channel.clone(),
                        message_id: message_id.clone(),
                        supports_file_attachments: true,
                        supports_attachment_spans: false,
                        supports_events: false,
                        supports_questions: false,
                    },
                    &|workspace| f.authority(&f.a, workspace),
                    offset,
                    4,
                    Some(WORKSPACE),
                )
            })
            .unwrap();
        let text = page["text"].as_str().unwrap();
        if (offset..offset + text.len()).contains(&(start as usize)) {
            let spans: Vec<ChannelAttachmentSpan> =
                serde_json::from_value(page["attachment_spans"].clone()).unwrap();
            assert_eq!(spans, body.attachment_spans);
            assert!(
                offset + text.len() < spans[0].end as usize,
                "test must cross a page boundary"
            );
            found = true;
        } else {
            assert!(page.get("attachment_spans").is_none());
        }
        assert_eq!(page.get("attachment_labels").is_some(), offset == 0);
        reassembled.push_str(text);
        if let Some(next) = page["next_offset"].as_u64() {
            assert_eq!(next as usize, reassembled.len());
            offset = next as usize;
        } else {
            break;
        }
    }
    assert!(found);
    assert_eq!(reassembled.as_bytes(), body.text.as_bytes());
    let mut altered = body.clone();
    let last = altered.text.rfind("[Image 1]").unwrap() as u32;
    altered.attachment_spans[0].start = last;
    altered.attachment_spans[0].end = last + "[Image 1]".len() as u32;
    assert!(f.as_actor(&f.a, send(&channel, altered)).is_err());

    for supports_attachment_spans in [false, true] {
        let request = ChannelRequest::History {
            channel_id: channel.clone(),
            before: None,
            after: None,
            limit: 1,
            supports_file_attachments: true,
            supports_attachment_spans,
            supports_events: false,
            supports_questions: false,
        };
        let ChannelResponse::History {
            messages,
            supports_attachment_spans: advertised,
            ..
        } = f.request(request).unwrap()
        else {
            panic!("expected history")
        };
        assert_eq!(advertised, supports_attachment_spans);
        let [message] = messages.as_slice() else {
            panic!("expected one message")
        };
        assert_eq!(message.text, body.text);
        assert_eq!(message.attachments[0].id, body.attachments[0]);
        assert_eq!(
            message.attachment_spans.as_slice(),
            if supports_attachment_spans {
                &body.attachment_spans
            } else {
                &[][..]
            }
        );
    }
}

fn subscribe(
    channel_id: &ChannelId,
    after: Option<u64>,
    limit: u16,
    wait_ms: u32,
) -> ChannelRequest {
    ChannelRequest::Subscribe {
        channel_id: channel_id.clone(),
        after: after.map(|sequence| ChannelCursor {
            channel_id: channel_id.clone(),
            sequence,
        }),
        limit,
        wait_ms,
        supports_questions: false,
    }
}

fn mark(channel_id: &ChannelId, through: u64) -> ChannelRequest {
    ChannelRequest::MarkRead {
        channel_id: channel_id.clone(),
        through,
    }
}

fn png() -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
    encoder.set_color(png::ColorType::Rgb);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&[24, 42, 71])
        .unwrap();
    bytes
}

fn upload(channel: &ChannelId, bytes: Vec<u8>) -> ChannelRequest {
    ChannelRequest::UploadAttachment {
        channel_id: channel.clone(),
        upload: AttachmentUpload {
            media_type: AttachmentMediaType::Png,
            alt_text: Some("Example".into()),
            bytes,
        },
    }
}

fn uploaded(response: ChannelResponse) -> AttachmentDescriptor {
    let ChannelResponse::AttachmentUploaded { attachment } = response else {
        panic!("attachment upload reply")
    };
    attachment
}

#[test]
fn access_revocation_and_retry_freeze_target_without_replay() {
    let f = Fixture::new();
    let id = f.create(
        &f.a,
        WORKSPACE,
        MembershipMode::Explicit,
        Vec::new(),
        ChannelSettings::default(),
    );
    assert!(f.list(&f.a).iter().any(|channel| channel.id == id));
    assert!(!f.list(&f.b).iter().any(|channel| channel.id == id));
    assert!(f.as_actor(&f.b, messages(&id, None, 1)).is_err());
    assert!(f.as_actor(&f.b, send(&id, post("intruder"))).is_err());
    assert!(
        f.as_actor(
            &f.a,
            ChannelRequest::SetMembership {
                channel_id: id.clone(),
                membership: MembershipMode::Explicit,
                members: vec![f.a.id.clone(), f.b.id.clone()],
            }
        )
        .is_err()
    );
    assert!(
        f.request(ChannelRequest::SetMembership {
            channel_id: id.clone(),
            membership: MembershipMode::Explicit,
            members: vec![ParticipantId("outside".into())],
        })
        .is_err()
    );

    let set = |ids| ChannelRequest::SetMembership {
        channel_id: id.clone(),
        membership: MembershipMode::Explicit,
        members: ids,
    };
    f.request(set(vec![f.a.id.clone(), f.b.id.clone()]))
        .unwrap();
    let mut request = post("address-b");
    request.mentions.push(f.b.id.clone());
    let accepted = f.as_actor(&f.a, send(&id, request.clone())).unwrap();
    let message = posted(accepted.clone());
    assert_eq!(message.author, f.a);
    assert_eq!(
        f.work(&message.id),
        [(f.b.id.0.clone(), Some("launch-b".into()), true, true)]
    );

    f.request(set(vec![f.a.id.clone()])).unwrap();
    f.request(ChannelRequest::SetSettings {
        channel_id: id.clone(),
        settings: quiet(),
    })
    .unwrap();
    assert!(f.as_actor(&f.b, messages(&id, None, 1)).is_err());
    assert!(
        f.as_actor(
            &f.b,
            ChannelRequest::Read {
                supports_file_attachments: true,
                supports_attachment_spans: false,
                supports_events: false,
                supports_questions: false,
                channel_id: id.clone(),
                message_id: message.id.clone()
            }
        )
        .is_err()
    );
    assert_eq!(
        f.as_actor(&f.b, subscribe(&id, Some(0), 1, 0)).unwrap(),
        ChannelResponse::Changes {
            cursor: ChannelCursor {
                channel_id: id.clone(),
                sequence: 0
            },
            changes: Vec::new(),
            more: false,
            status: ChannelSubscriptionStatus::Closed,
        }
    );
    assert_eq!(
        f.as_actor(&f.a, send(&id, request.clone())).unwrap(),
        accepted
    );
    let original = request.clone();
    request.idempotency_key = "stale-mention".into();
    assert!(f.as_actor(&f.a, send(&id, request)).is_err());
    assert_eq!(
        f.work(&message.id),
        [(f.b.id.0.clone(), Some("launch-b".into()), true, false)]
    );

    f.request(set(vec![f.b.id.clone()])).unwrap();
    assert!(f.as_actor(&f.a, send(&id, original)).is_err());
    assert!(
        f.as_actor(
            &f.b,
            ChannelRequest::Read {
                supports_file_attachments: true,
                supports_attachment_spans: false,
                supports_events: false,
                supports_questions: false,
                channel_id: id.clone(),
                message_id: message.id.clone()
            }
        )
        .is_ok()
    );
    assert!(!f.work(&message.id)[0].3);
}

#[test]
fn typed_mentions_and_policy_select_only_current_agents_and_preserve_unread_attention() {
    let f = Fixture::new();
    let settings = ChannelSettings {
        user_wake: WakePolicy::AddressedOrAll,
        agent_wake: WakePolicy::AddressedOnly,
        attention_questions: true,
        attention_reports: false,
        ..ChannelSettings::default()
    };
    let id = f.wide(settings);
    let literal = posted(f.request(send(&id, post("literal"))).unwrap());
    assert_eq!(
        f.work(&literal.id),
        [
            (f.a.id.0.clone(), Some("launch-a".into()), false, true),
            (f.b.id.0.clone(), Some("launch-b".into()), false, true),
        ]
    );

    let roster = |after| ChannelRequest::UserRoster {
        workspace_id: WORKSPACE.into(),
        channel_id: Some(id.clone()),
        after,
        limit: 2,
    };
    let entry = |participant: &Participant, launch: &str| ChannelRosterEntry {
        model: None,
        participant: participant.clone(),
        binding: Some(ChannelMentionBinding {
            participant_id: participant.id.clone(),
            launch_id: launch.into(),
            binding_generation: 1,
        }),
        role: None,
    };
    let a = entry(&f.a, "launch-a");
    let b = entry(&f.b, "launch-b");
    assert_eq!(
        f.request(roster(None)).unwrap(),
        ChannelResponse::UserRoster {
            participants: vec![a, b.clone()],
            next_after: Some(f.b.id.clone()),
        }
    );
    assert_eq!(
        f.request(roster(Some(f.b.id.clone()))).unwrap(),
        ChannelResponse::UserRoster {
            participants: vec![ChannelRosterEntry {
                model: None,
                participant: f.user.clone(),
                binding: None,
                role: None,
            }],
            next_after: None,
        }
    );
    let binding = b.binding.unwrap();

    let mut directed = post("directed");
    directed.mentions.push(f.b.id.clone());
    directed.reply_to = Some(literal.id.clone());
    let error = f
        .request(send(&id, directed.clone()))
        .unwrap_err()
        .to_string();
    assert!(error.contains("require an exact binding"), "{error}");
    let addressed = posted(
        f.request(send_user(&id, directed, vec![binding.clone()]))
            .unwrap(),
    );
    assert_eq!(
        f.work(&addressed.id),
        [(f.b.id.0.clone(), Some("launch-b".into()), true, true)]
    );

    f.request(ChannelRequest::SetSettings {
        channel_id: id.clone(),
        settings: ChannelSettings {
            user_wake: WakePolicy::All,
            ..settings
        },
    })
    .unwrap();
    let mut broad = post("broad");
    broad.mentions.push(f.b.id.clone());
    let broad = posted(f.request(send_user(&id, broad, vec![binding])).unwrap());
    assert_eq!(
        f.work(&broad.id),
        [
            (f.a.id.0.clone(), Some("launch-a".into()), false, true),
            (f.b.id.0.clone(), Some("launch-b".into()), true, true),
        ]
    );

    let mut question = post("question");
    question.intent = PostIntent::Question;
    question
        .mentions
        .extend([f.a.id.clone(), f.user.id.clone()]);
    let attention = posted(f.as_actor(&f.a, send(&id, question)).unwrap());
    assert_eq!(f.work(&attention.id), [(String::new(), None, false, true)]);
    let unread = |actor| {
        let channel = f
            .list(actor)
            .into_iter()
            .find(|channel| channel.id == id)
            .unwrap();
        (channel.unread_attention, channel.unread_attention_count)
    };
    assert_eq!(unread(&f.user), (true, 1));
    assert_eq!(unread(&f.a), (false, 0));
    f.as_actor(&f.a, mark(&id, attention.sequence)).unwrap();
    assert_eq!(unread(&f.user), (true, 1));
    f.request(mark(&id, addressed.sequence)).unwrap();
    assert_eq!(unread(&f.user), (true, 1));
    f.request(mark(&id, attention.sequence)).unwrap();
    assert_eq!(unread(&f.user), (false, 0));

    let mut own = post("own-question");
    own.intent = PostIntent::Question;
    assert!(matches!(
        f.request(send(&id, own)).unwrap(),
        ChannelResponse::Posted {
            attention: false,
            ..
        }
    ));
    let mut report = post("report");
    report.intent = PostIntent::Report;
    assert!(matches!(
        f.as_actor(&f.b, send(&id, report)).unwrap(),
        ChannelResponse::Posted {
            wake_count: 0,
            attention: false,
            ..
        }
    ));
    assert_eq!(unread(&f.user), (false, 0));

    let late = Participant {
        id: ParticipantId("later".into()),
        kind: ParticipantKind::Agent,
        display_name: f.b.display_name.clone(),
    };
    assert!(
        f.engine
            .request(
                messages(&id, None, 1),
                |workspace| f.authority(&late, workspace),
                |_| true,
                || false
            )
            .is_ok()
    );
}

#[test]
fn reply_wakes_the_exact_agent_author_once_with_or_without_a_mention() {
    for (policy, mention_author) in [
        (WakePolicy::None, false),
        (WakePolicy::AddressedOnly, false),
        (WakePolicy::AddressedOnly, true),
        (WakePolicy::All, false),
    ] {
        let f = Fixture::new();
        let channel = f.wide(quiet());
        let original = posted(f.as_actor(&f.a, send(&channel, post("original"))).unwrap());
        f.request(ChannelRequest::SetSettings {
            channel_id: channel.clone(),
            settings: ChannelSettings {
                agent_wake: policy,
                ..quiet()
            },
        })
        .unwrap();
        let mut reply = post("reply");
        reply.reply_to = Some(original.id.clone());
        if mention_author {
            reply.mentions.push(f.a.id.clone());
        }
        let request = send(&channel, reply);
        let receipt = f.as_actor(&f.b, request.clone()).unwrap();
        let ChannelResponse::Posted {
            message,
            wake_count: 1,
            attention: false,
            reply_ack: None,
            ..
        } = &receipt
        else {
            panic!("expected exactly one agent wake: {receipt:?}");
        };
        assert_eq!(message.reply_to.as_ref(), Some(&original.id));
        assert_eq!(message.mentions.contains(&f.a.id), mention_author);

        let mut wrong_binding = f.wake_claim("wrong-binding", 1);
        wrong_binding.recipient.binding += 1;
        assert!(f.claim(&wrong_binding).is_none());
        let claim = f.wake_claim("reply-wake", 2);
        let wake = f.claim(&claim).unwrap();
        assert_eq!(wake.channel_id, channel);
        assert_eq!(wake.pending_count, 1);
        assert_eq!(wake.addressed_message_id.as_ref(), Some(&message.id));
        assert_eq!(
            f.wake_lookup(&claim, None).unwrap()["messages"][0]["id"],
            message.id.as_ref()
        );
        assert!(f.settle(&claim, "accepted", None, || Ok(())).unwrap());

        let f = f.reopen();
        assert_eq!(f.as_actor(&f.b, request).unwrap(), receipt);
        assert!(f.claim(&f.wake_claim("no-duplicate", 3)).is_none());
    }
}

#[test]
fn reply_wake_is_additive_to_mentions_and_automatic_policy() {
    for (policy, mention_other) in [
        (WakePolicy::AddressedOnly, true),
        (WakePolicy::All, false),
        (WakePolicy::CoordinatorFirst, false),
    ] {
        let f = Fixture::new();
        let channel = f.wide(ChannelSettings {
            user_wake: policy,
            ..quiet()
        });
        let original = posted(f.as_actor(&f.a, send(&channel, post("original"))).unwrap());
        let mut reply = post("reply");
        reply.reply_to = Some(original.id);
        let request = if mention_other {
            reply.mentions.push(f.b.id.clone());
            send_user(
                &channel,
                reply,
                vec![ChannelMentionBinding {
                    participant_id: f.b.id.clone(),
                    launch_id: "launch-b".into(),
                    binding_generation: 1,
                }],
            )
        } else {
            send(&channel, reply)
        };
        let ChannelResponse::Posted {
            message,
            wake_count: 2,
            ..
        } = f.request(request).unwrap()
        else {
            panic!("expected both the reply author and the ordinary recipient");
        };
        assert_eq!(
            f.work(&message.id),
            [
                (f.a.id.0.clone(), Some("launch-a".into()), true, true),
                (
                    f.b.id.0.clone(),
                    Some("launch-b".into()),
                    mention_other,
                    true
                ),
            ]
        );
    }
}

#[test]
fn reply_does_not_wake_self_user_or_ineligible_agent_author() {
    let f = Fixture::new();
    let channel = f.create(
        &f.user,
        WORKSPACE,
        MembershipMode::Explicit,
        vec![f.a.id.clone(), f.b.id.clone()],
        quiet(),
    );
    let original = posted(f.as_actor(&f.a, send(&channel, post("original"))).unwrap());
    let user_original = posted(f.request(send(&channel, post("user-original"))).unwrap());
    let reply = |key, target: &MessageId| {
        let mut reply = post(key);
        reply.reply_to = Some(target.clone());
        send(&channel, reply)
    };
    let without_target = |actor, request| {
        f.engine
            .request_routed(
                request,
                |workspace, scope| {
                    assert!(matches!(scope, super::RosterScope::WithoutAgents));
                    f.authority(actor, workspace)
                },
                |_| true,
                || false,
                super::ChannelRoutes {
                    workspace: Some(WORKSPACE),
                    exact_mentions: None,
                    publish: &|_| unreachable!(),
                    binding_live: &|_, _| unreachable!(),
                    direct_peer: &|_| unreachable!(),
                    fence_user_mentions: &|_, _| unreachable!(),
                },
            )
            .unwrap()
            .0
    };
    for (actor, reply, notifies_user) in [
        (&f.a, reply("self", &original.id), false),
        (&f.b, reply("user", &user_original.id), true),
    ] {
        let ChannelResponse::Posted {
            wake_count,
            attention,
            ..
        } = without_target(actor, reply)
        else {
            panic!("post reply")
        };
        assert_eq!((wake_count, attention), (0, notifies_user));
    }

    let live = Cell::new(true);
    let fence = std::sync::Mutex::new(());
    let (retired, _) = f
        .engine
        .request_routed(
            reply("retired", &original.id),
            |workspace, _| f.authority(&f.b, workspace),
            |_| true,
            || false,
            super::ChannelRoutes {
                workspace: Some(WORKSPACE),
                exact_mentions: Some(("launch-b", 1)),
                publish: &|_| panic!("a retired binding must not publish work"),
                binding_live: &|launch, generation| {
                    launch == "launch-a" && generation == 1 && live.get()
                },
                direct_peer: &|_| Ok(None),
                fence_user_mentions: &|_, _| {
                    live.set(false);
                    Ok(fence.lock().unwrap())
                },
            },
        )
        .unwrap();
    assert!(matches!(
        retired,
        ChannelResponse::Posted {
            wake_count: 0,
            attention: false,
            ..
        }
    ));

    f.request(ChannelRequest::SetMembership {
        channel_id: channel.clone(),
        membership: MembershipMode::Explicit,
        members: vec![f.b.id.clone()],
    })
    .unwrap();
    let excluded = without_target(&f.b, reply("excluded", &original.id));
    assert!(matches!(
        excluded,
        ChannelResponse::Posted {
            wake_count: 0,
            attention: false,
            ..
        }
    ));
    assert!(f.claim(&f.wake_claim("no-ineligible-work", 1)).is_none());
}

#[test]
fn reply_projection_starts_after_receipt_miss_and_respects_the_wake_policy() {
    use super::{ChannelRoutes, RosterScope};

    for policy in [WakePolicy::None, WakePolicy::CoordinatorFirst] {
        let f = Fixture::new();
        let channel = f.create(
            &f.user,
            WORKSPACE,
            MembershipMode::Explicit,
            vec![f.a.id.clone(), f.b.id.clone()],
            quiet(),
        );
        let parent = posted(f.as_actor(&f.a, send(&channel, post("parent"))).unwrap());
        f.request(ChannelRequest::SetSettings {
            channel_id: channel.clone(),
            settings: ChannelSettings {
                agent_wake: policy,
                ..quiet()
            },
        })
        .unwrap();
        let request = send(
            &channel,
            ChannelPost {
                reply_to: Some(parent.id),
                ..post("projected reply")
            },
        );
        let fence = std::sync::Mutex::new(());
        let admissions = Cell::new(0);
        let send_reply = |retry: bool| {
            admissions.set(0);
            f.engine.request_routed(
                request.clone(),
                |workspace, scope| {
                    let step = admissions.get();
                    admissions.set(step + 1);
                    let mut current = f.authority(&f.b, workspace)?;
                    match (retry, step, scope) {
                        (_, 0, RosterScope::WithoutAgents) => current
                            .participants
                            .retain(|entry| entry.actor.kind == ParticipantKind::User),
                        (false, 1, RosterScope::Participant(id)) if id == &f.a.id => {
                            current.participants.retain(|entry| entry.actor.id == *id)
                        }
                        (false, 2, RosterScope::Tenure("launch-a"))
                            if policy == WakePolicy::None =>
                        {
                            current.participants.retain(|entry| entry.actor == f.a);
                        }
                        (false, 2, RosterScope::Workspace)
                            if policy == WakePolicy::CoordinatorFirst => {}
                        _ => panic!("unsolicited reply routing projection"),
                    }
                    Ok(current)
                },
                |_| true,
                || false,
                ChannelRoutes {
                    workspace: Some(WORKSPACE),
                    exact_mentions: Some(("launch-b", 1)),
                    publish: &|_| assert!(!retry),
                    binding_live: &|_, _| {
                        assert!(!retry);
                        true
                    },
                    direct_peer: &|_| unreachable!(),
                    fence_user_mentions: &|_, _| {
                        assert!(!retry);
                        Ok(fence.lock().unwrap())
                    },
                },
            )
        };
        let (receipt, changed) = send_reply(false).unwrap();
        assert!(changed);
        assert_eq!(admissions.get(), 3);
        let ChannelResponse::Posted {
            message,
            wake_count: 1,
            ..
        } = &receipt
        else {
            panic!("expected exactly one wake for the explicit member");
        };
        assert_eq!(
            f.work(&message.id),
            [(f.a.id.0.clone(), Some("launch-a".into()), true, true)]
        );
        assert_eq!(send_reply(true).unwrap(), (receipt, false));
        assert_eq!(admissions.get(), 1);
    }
}

#[test]
fn optional_reply_wake_loss_does_not_discard_admitted_attention() {
    use super::{ChannelRoutes, RosterScope};

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Failure {
        Projection,
        Fence,
        FinalRecheck,
    }

    for (phase, closed) in [
        (Failure::Projection, true),
        (Failure::Fence, true),
        (Failure::FinalRecheck, true),
        (Failure::Projection, false),
        (Failure::Fence, false),
        (Failure::FinalRecheck, false),
    ] {
        let f = Fixture::new();
        let channel = f.wide(ChannelSettings {
            attention_reports: true,
            ..quiet()
        });
        let parent = posted(f.as_actor(&f.a, send(&channel, post("parent"))).unwrap());
        let fence = std::sync::Mutex::new(());
        let checked = Cell::new(false);
        let lost = || {
            if closed {
                anyhow::Error::new(ChannelAccessLost)
            } else {
                anyhow::anyhow!("registry health failure")
            }
        };
        let result = f.engine.request_routed(
            send(
                &channel,
                ChannelPost {
                    intent: PostIntent::Report,
                    reply_to: Some(parent.id),
                    ..post("admitted report")
                },
            ),
            |workspace, scope| {
                if matches!(
                    (phase, scope),
                    (Failure::Projection, RosterScope::Participant(_))
                        | (Failure::FinalRecheck, RosterScope::Tenure("launch-a"))
                ) {
                    checked.set(true);
                    return Err(lost());
                }
                f.authority(&f.b, workspace)
            },
            |_| true,
            || false,
            ChannelRoutes {
                workspace: Some(WORKSPACE),
                exact_mentions: Some(("launch-b", 1)),
                publish: &|_| panic!("optional wake failed final admission"),
                binding_live: &|_, _| true,
                direct_peer: &|_| unreachable!(),
                fence_user_mentions: &|_, _| {
                    if phase == Failure::Fence {
                        checked.set(true);
                        return Err(lost());
                    }
                    Ok(fence.lock().unwrap())
                },
            },
        );
        assert!(checked.get());
        if closed {
            let (
                ChannelResponse::Posted {
                    message,
                    attention: true,
                    wake_count: 0,
                    ..
                },
                true,
            ) = result.unwrap()
            else {
                panic!("expected the report and its durable attention without an agent wake");
            };
            let event = super::store::AttentionStore::open(f.root.path())
                .unwrap()
                .unwrap()
                .next()
                .unwrap()
                .unwrap();
            assert_eq!(event.channel_id, channel);
            assert_eq!(event.message_id, message.id);
            assert_eq!(event.posted_at_ms, message.posted_at_ms);
            assert_eq!(f.work(&message.id), [(String::new(), None, false, true)]);
        } else {
            assert_eq!(result.unwrap_err().to_string(), "registry health failure");
            assert_eq!(
                f.list(&f.user)
                    .into_iter()
                    .find(|row| row.id == channel)
                    .unwrap()
                    .last_sequence,
                1
            );
        }
    }
}

#[test]
fn saturated_queue_revalidates_the_reply_author_before_rejecting() {
    for retire_during_reclaim in [false, true] {
        let f = Fixture::new();
        let channel = f.wide(quiet());
        let parent = posted(f.as_actor(&f.a, send(&channel, post("parent"))).unwrap());
        f.sql(
            "WITH RECURSIVE fill(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM fill WHERE x<4096)
             INSERT INTO notification_work(channel_id,message_id,participant_id,launch_id,addressed)
             SELECT p.channel_id,p.id,'queued-'||x,'full-queue',0 FROM fill CROSS JOIN posts p;",
        );
        let live = Cell::new(true);
        let reclaimed = Cell::new(false);
        let fenced = Cell::new(0);
        let fence = std::sync::Mutex::new(());
        let (receipt, _) = f
            .engine
            .request_routed(
                send(
                    &channel,
                    ChannelPost {
                        reply_to: Some(parent.id.clone()),
                        ..post("reply with full queue")
                    },
                ),
                |workspace, _| f.authority(&f.b, workspace),
                |_| true,
                || false,
                super::ChannelRoutes {
                    workspace: Some(WORKSPACE),
                    exact_mentions: Some(("launch-b", 1)),
                    publish: &|_| panic!("a retired author must not receive new work"),
                    binding_live: &|launch, _| match launch {
                        "launch-a" => live.get(),
                        "full-queue" => {
                            assert!(retire_during_reclaim && fence.try_lock().is_ok());
                            reclaimed.set(true);
                            live.set(false);
                            true
                        }
                        _ => panic!("unexpected capacity check"),
                    },
                    direct_peer: &|_| unreachable!(),
                    fence_user_mentions: &|_, _| {
                        fenced.set(fenced.get() + 1);
                        if !retire_during_reclaim {
                            live.set(false);
                        }
                        Ok(fence.lock().unwrap())
                    },
                },
            )
            .unwrap();
        assert_eq!(fenced.get(), if retire_during_reclaim { 2 } else { 1 });
        assert_eq!(reclaimed.get(), retire_during_reclaim);
        let ChannelResponse::Posted {
            message,
            wake_count: 0,
            ..
        } = receipt
        else {
            panic!("the retired author must not consume capacity");
        };
        assert_eq!(message.sequence, 2);
        assert!(f.work(&message.id).is_empty());
        assert_eq!(f.work(&parent.id).iter().filter(|row| row.3).count(), 4096);
    }
}

#[test]
fn ordinary_reply_leaves_read_delivery_available_for_explicit_ack() {
    let f = Fixture::new();
    let channel = f.wide(waking());
    let original = posted(f.request(send(&channel, post("original"))).unwrap());
    let claim = f.wake_claim("original-wake", 1);
    f.claim(&claim).unwrap();
    assert_eq!(
        f.wake_lookup(&claim, Some(2048)).unwrap()["post"]["message"]["id"],
        original.id.as_ref()
    );

    let mut reply = post("reply");
    reply.reply_to = Some(original.id.clone());
    let receipt = f.as_actor(&f.a, send(&channel, reply)).unwrap();
    assert!(matches!(
        receipt,
        ChannelResponse::Posted {
            reply_ack: None,
            ..
        }
    ));
    assert!(
        f.engine
            .with_store(|store| store.acknowledge_channel_post(
                &channel,
                &original.id,
                claim.recipient,
                WORKSPACE,
                &|workspace| f.authority(&f.a, workspace)
            ))
            .unwrap()
    );
}

#[test]
fn questions_are_refused_without_storing_their_fallback_or_changing_the_channel() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let existing = posted(f.as_actor(&f.a, send(&channel, post("existing"))).unwrap());
    let form = ChannelPost {
        intent: PostIntent::Question,
        questions: vec![Question {
            id: "go".into(),
            ask: "Start now?".into(),
            kind: QuestionKind::YesNo,
            options: Vec::new(),
            other: true,
            optional: false,
        }],
        ..post("form")
    };
    let resolve = ChannelRequest::ResolveQuestion {
        channel_id: channel.clone(),
        message_id: existing.id,
        idempotency_key: "dismiss".into(),
        action: QuestionAction::Dismiss {},
    };
    for (actor, request) in [(&f.a, send(&channel, form)), (&f.user, resolve)] {
        let error = f.as_actor(actor, request).unwrap_err().to_string();
        assert!(error.contains("does not support structured questions"));
    }
    let next = posted(f.as_actor(&f.a, send(&channel, post("form"))).unwrap());
    assert_eq!(next.sequence, existing.sequence + 1);
}

#[test]
fn reply_ack_rolls_back_with_post_and_replays_its_original_receipt() {
    let f = Fixture::new();
    let channel = f.wide(ChannelSettings {
        agent_wake: WakePolicy::All,
        ..quiet()
    });
    let original = posted(f.as_actor(&f.b, send(&channel, post("original"))).unwrap());
    let attachment = uploaded(f.as_actor(&f.a, upload(&channel, png())).unwrap());
    let reply = ChannelPost {
        reply_to: Some(original.id.clone()),
        acknowledge_reply: true,
        attachments: vec![attachment.id.clone()],
        ..post("reply")
    };
    let send_reply = |f: &Fixture, actor: &Participant, exact_mentions, reply| {
        let fence = std::sync::Mutex::new(());
        f.engine.request_routed(
            send(&channel, reply),
            |workspace, _| f.authority(actor, workspace),
            |_| true,
            || false,
            super::ChannelRoutes {
                workspace: Some(WORKSPACE),
                exact_mentions,
                publish: &|_| {},
                binding_live: &|_, _| true,
                direct_peer: &|_| Ok(None),
                fence_user_mentions: &|_, _| Ok(fence.lock().unwrap()),
            },
        )
    };
    let claim = f.wake_claim("original-wake", 1);
    let caller = Some(("launch-a", 1));
    for (actor, binding, error) in [
        (&f.a, caller, "before acknowledging it"),
        (&f.user, None, "requires agent authority"),
        (&f.a, None, "requires a current agent binding"),
        (
            &f.b,
            Some(("launch-b", 1)),
            "no delivery for this channel post",
        ),
    ] {
        let actual = send_reply(&f, actor, binding, reply.clone())
            .unwrap_err()
            .to_string();
        assert!(actual.contains(error), "{actual}");
    }
    f.claim(&claim).unwrap();
    let delivery = f.wake_lookup(&claim, Some(2048)).unwrap();
    assert_eq!(delivery["post"]["message"]["id"], original.id.as_ref());
    assert!(f.settle(&claim, "accepted", None, || Ok(())).unwrap());
    let actual = send_reply(&f, &f.a, Some(("launch-a", 2)), reply.clone())
        .unwrap_err()
        .to_string();
    assert!(
        actual.contains("no delivery for this channel post"),
        "{actual}"
    );

    f.sql(
        "CREATE TRIGGER reject_reply_wake BEFORE INSERT ON notification_work
         WHEN NEW.participant_id='participant-b'
         BEGIN SELECT RAISE(ABORT,'reply wake blocked'); END;",
    );
    let actual = send_reply(&f, &f.a, caller, reply.clone())
        .unwrap_err()
        .to_string();
    assert!(actual.contains("reply wake blocked"), "{actual}");
    assert_eq!(f.reply_ack_receipt_count(), 0);
    assert_eq!(f.staged_bytes(), u64::from(attachment.byte_len));
    assert!(matches!(
        f.request(messages(&channel, None, 4)).unwrap(),
        ChannelResponse::History { messages, .. } if messages.len() == 1
    ));
    f.sql("DROP TRIGGER reject_reply_wake;");

    let (receipt, changed) = send_reply(&f, &f.a, caller, reply.clone()).unwrap();
    assert!(changed);
    assert_eq!(f.staged_bytes(), 0);
    let ack = |acknowledged| ChannelReplyAck {
        message_id: original.id.clone(),
        acknowledged,
    };
    assert!(matches!(
        &receipt,
        ChannelResponse::Posted { message, reply_ack: Some(actual), wake_count: 1, .. }
            if actual == &ack(true) && message.sequence == 2 && message.attachments == [attachment.id]
    ));
    let mut conflicting = reply.clone();
    conflicting.acknowledge_reply = false;
    let actual = send_reply(&f, &f.a, caller, conflicting)
        .unwrap_err()
        .to_string();
    assert!(
        actual.contains("conflicts with an existing retry key"),
        "{actual}"
    );
    let already = ChannelPost {
        idempotency_key: "already-acked".into(),
        ..reply.clone()
    };
    let (already_receipt, changed) = send_reply(&f, &f.a, caller, already.clone()).unwrap();
    assert!(changed);
    assert!(matches!(
        &already_receipt,
        ChannelResponse::Posted { message, reply_ack: Some(actual), .. }
            if actual == &ack(false) && message.sequence == 3
    ));
    assert_eq!(f.reply_ack_receipt_count(), 2);
    let f = f.reopen();
    assert_eq!(
        send_reply(&f, &f.a, caller, reply).unwrap(),
        (receipt, false)
    );
    assert_eq!(
        send_reply(&f, &f.a, caller, already).unwrap(),
        (already_receipt, false)
    );
    assert_eq!(
        f.wake_record("original-wake"),
        (false, Some("accepted".into()), None)
    );
}

#[test]
fn wake_source_rechecks_read_authority_and_omits_unavailable_links() {
    let f = Fixture::new();
    let source_channel = f.create(
        &f.user,
        WORKSPACE,
        MembershipMode::Explicit,
        vec![f.a.id.clone()],
        quiet(),
    );
    let ChannelResponse::Channel {
        channel: destination,
    } = f
        .request(ChannelRequest::Create {
            workspace_id: WORKSPACE.into(),
            name: "wake destination".into(),
            membership: MembershipMode::WorkspaceWide,
            members: Vec::new(),
            settings: ChannelSettings {
                user_wake: WakePolicy::All,
                ..quiet()
            },
        })
        .unwrap()
    else {
        panic!("create reply")
    };
    let attachment = uploaded(f.request(upload(&source_channel, png())).unwrap());
    let mut original = post("original");
    original.attachments.push(attachment.id.clone());
    let original = posted(f.request(send(&source_channel, original)).unwrap());
    let recipient = ChannelRecipient {
        launch: "launch-a",
        binding: 1,
        participant: f.a.id.as_ref(),
    };
    let admit = |workspace: &str| f.authority(&f.a, workspace);
    let linked = |key, channel_id, message_id| {
        let mut link = post(key);
        link.source = Some(Box::new(ChannelSource {
            channel_id,
            message_id,
        }));
        f.request(send(&destination.id, link)).unwrap();
        f.engine
            .with_store(|store| {
                store.claim_wakes(
                    &ChannelClaim {
                        recipient,
                        batch_id: key,
                        receiver_id: "receiver",
                        generation: 1,
                        deadline: u64::MAX / 2,
                    },
                    None,
                    &admit,
                    || Ok(()),
                )
            })
            .unwrap()
            .expect("linked post enqueued a wake")
    };
    let lookup = |wake: &ChannelWake, include_source: bool, connected: &dyn Fn() -> bool| {
        f.engine.with_store(|store| {
            store.channel_wake_lookup(
                recipient,
                wake.batch_id.clone(),
                Some(16),
                None,
                include_source.then_some(WORKSPACE),
                super::ChannelWakeAccess {
                    admit: &admit,
                    author_mention: &|_, _| unreachable!("fixture posts are user-authored"),
                    connected,
                },
            )
        })
    };
    let accessible = linked("accessible", source_channel.clone(), original.id.clone());
    let expanded = lookup(&accessible, true, &|| true).unwrap();
    assert_eq!(
        expanded["post"]["source"]["message"]["id"],
        original.id.as_ref()
    );
    assert_eq!(
        expanded["post"]["source"]["attachments"],
        serde_json::json!([attachment])
    );
    assert_eq!(
        expanded["post"]["source"]["reply_target"],
        serde_json::json!({"channel_id": source_channel, "reply_to": original.id})
    );
    let only_destination = || {
        let first = AtomicBool::new(true);
        move || first.swap(false, Ordering::Relaxed)
    };
    assert!(lookup(&accessible, false, &|| true).is_ok());
    let error = lookup(&accessible, true, &only_destination()).unwrap_err();
    assert!(
        error
            .chain()
            .any(|cause| cause.to_string() == "channel request disconnected")
    );

    let missing_message = linked(
        "missing-message",
        source_channel.clone(),
        MessageId("missing-post".into()),
    );
    let missing_channel = linked(
        "missing-channel",
        ChannelId("missing-channel".into()),
        original.id.clone(),
    );
    let foreign = f.create(
        &f.user,
        OTHER_WORKSPACE,
        MembershipMode::WorkspaceWide,
        Vec::new(),
        quiet(),
    );
    let foreign_post = posted(f.request(send(&foreign, post("foreign"))).unwrap());
    let denied = linked("foreign-source", foreign, foreign_post.id);
    for wake in [&missing_message, &missing_channel, &denied] {
        let omitted = lookup(wake, true, &|| true).unwrap();
        assert!(omitted["post"].get("source").is_none());
        assert_eq!(omitted, lookup(wake, false, &|| true).unwrap());
    }
    f.request(ChannelRequest::SetMembership {
        channel_id: source_channel,
        membership: MembershipMode::Explicit,
        members: Vec::new(),
    })
    .unwrap();
    let revoked = lookup(&accessible, true, &|| true).unwrap();
    assert!(revoked["post"].get("source").is_none());
    assert_eq!(revoked, lookup(&accessible, false, &|| true).unwrap());
}

#[test]
fn wake_claim_uses_oldest_channel_and_caps_each_batch_in_sequence_order() {
    let f = Fixture::new();
    let first = f.wide(quiet());
    f.request(send(&first, post("quiet-history"))).unwrap();
    f.request(ChannelRequest::SetSettings {
        channel_id: first.clone(),
        settings: waking(),
    })
    .unwrap();
    let desk = f
        .list(&f.user)
        .into_iter()
        .find(|c| c.name == "#desk")
        .unwrap()
        .id;
    let older = posted(f.request(send(&first, post("first"))).unwrap());
    let between = posted(f.request(send(&desk, post("between"))).unwrap());
    let mut remaining = vec![older.id];
    for sequence in 2..=33 {
        let mut next = post(&format!("post-{sequence}"));
        let request = if matches!(sequence, 2 | 32 | 33) {
            next.mentions.push(f.a.id.clone());
            send_user(
                &first,
                next,
                vec![ChannelMentionBinding {
                    participant_id: f.a.id.clone(),
                    launch_id: "launch-a".into(),
                    binding_generation: 1,
                }],
            )
        } else {
            send(&first, next)
        };
        remaining.push(posted(f.request(request).unwrap()).id);
    }

    let claim = f.wake_claim("first-32", 1);
    let first_batch = f.claim(&claim).unwrap();
    assert_eq!(first_batch.channel_id, first);
    assert_eq!(first_batch.pending_count, 32);
    assert_eq!(
        first_batch.addressed_message_id.as_ref(),
        Some(&remaining[31])
    );
    let lookup = f.wake_lookup(&claim, None).unwrap();
    let messages = lookup["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 32);
    for (index, item) in messages.iter().enumerate() {
        assert_eq!(item["id"], remaining[index].as_ref());
        assert_eq!(item["sequence"], index + 2);
    }

    let claim = f.wake_claim("between", 2);
    let second = f.claim(&claim).unwrap();
    assert_eq!(second.channel_id, desk);
    assert_eq!(second.pending_count, 1);
    let expanded = f.wake_lookup(&claim, Some(16)).unwrap();
    let exact = f
        .engine
        .with_store(|store| {
            store.compact_message(
                ChannelRequest::Read {
                    supports_attachment_spans: false,
                    supports_events: false,
                    supports_questions: false,
                    supports_file_attachments: true,
                    channel_id: ChannelId("#desk".into()),
                    message_id: between.id.clone(),
                },
                &|workspace| f.authority(&f.a, workspace),
                0,
                16,
                Some(WORKSPACE),
            )
        })
        .unwrap();
    assert_eq!(exact["reply_target"], expanded["post"]["reply_target"]);
    assert_eq!(
        exact["reply_target"],
        serde_json::json!({"channel_id": desk, "reply_to": between.id})
    );

    let tail = f.claim(&f.wake_claim("tail", 3)).unwrap();
    assert_eq!(tail.channel_id, first);
    assert_eq!(tail.pending_count, 1);
    assert_eq!(tail.addressed_message_id.as_ref(), Some(&remaining[32]));
    assert!(f.claim(&f.wake_claim("no-replay", 4)).is_none());
}

#[test]
fn wake_revocation_refunds_capacity_without_losing_exact_native_confirmation() {
    let f = Fixture::new();
    let channel = f.create(
        &f.user,
        WORKSPACE,
        MembershipMode::Explicit,
        vec![f.a.id.clone()],
        waking(),
    );
    let recorded = f.wake_claim("recorded", 1);
    f.request(send(&channel, post("recorded"))).unwrap();
    f.claim(&recorded).unwrap();
    assert!(f.settle(&recorded, "accepted", None, || Ok(())).unwrap());
    assert!(f.wake_lookup(&recorded, None).is_ok());

    let active = f.wake_claim("active", 2);
    f.request(send(&channel, post("active"))).unwrap();
    f.claim(&active).unwrap();
    assert!(f.wake_current(&active));
    assert!(f.wake_lookup(&active, None).is_ok());
    let queued = posted(f.request(send(&channel, post("not-yet-claimed"))).unwrap());

    let membership = |members| ChannelRequest::SetMembership {
        channel_id: channel.clone(),
        membership: MembershipMode::Explicit,
        members,
    };
    f.request(membership(Vec::new())).unwrap();
    assert!(!f.wake_current(&active));
    assert!(
        f.wake_lookup(&active, None)
            .unwrap_err()
            .is::<ChannelAccessLost>()
    );
    assert!(f.work(&queued.id).iter().all(|entry| !entry.3));
    assert_eq!(
        f.wake_record(recorded.batch_id),
        (true, Some("accepted".into()), None)
    );
    assert_eq!(f.wake_record(active.batch_id), (true, None, None));

    f.request(membership(vec![f.a.id.clone()])).unwrap();
    assert!(f.as_actor(&f.a, messages(&channel, None, 3)).is_ok());
    for claim in [&recorded, &active] {
        assert!(!f.wake_current(claim));
        assert!(
            f.wake_lookup(claim, None)
                .unwrap_err()
                .is::<ChannelAccessLost>()
        );
    }
    assert!(f.claim(&f.wake_claim("no-replay", 3)).is_none());

    // Leave just one pending slot. The revoked batch must not consume it or be settled by reclaim.
    f.sql(
        "WITH RECURSIVE fill(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM fill WHERE x<4095)
         INSERT INTO notification_work(channel_id,message_id,participant_id,launch_id,addressed)
         SELECT p.channel_id,p.id,'extra-'||x,'launch-b',0 FROM fill CROSS JOIN posts p
         WHERE p.request_key='not-yet-claimed';",
    );
    f.request(send(&channel, post("after-readd"))).unwrap();
    let next = f.wake_claim("after-readd", 4);
    assert_eq!(f.claim(&next).unwrap().pending_count, 1);
    assert!(f.wake_current(&next));
    assert_eq!(f.wake_record(active.batch_id), (true, None, None));
    assert!(
        f.settle(&active, "failed", Some("native rejection"), || Ok(()))
            .unwrap()
    );
    assert_eq!(
        f.wake_record(active.batch_id),
        (true, Some("failed".into()), Some("native rejection".into()))
    );
    assert!(f.wake_current(&next));
    assert!(f.claim(&f.wake_claim("still-no-replay", 5)).is_none());
}

#[test]
fn wake_native_outcomes_are_exact_durable_and_not_overwritten() {
    let f = Fixture::new();
    let channel = f.wide(waking());
    for (generation, outcome, reason) in [
        (1, "accepted", None),
        (2, "failed", Some("native rejected")),
        (3, "unknown", Some("native returned no result")),
    ] {
        let claim = f.wake_claim(outcome, generation);
        let message = posted(f.request(send(&channel, post(outcome))).unwrap());
        let reject = || anyhow::bail!("receiver replaced before commit");
        assert!(
            f.engine
                .with_store(|store| {
                    store.claim_wakes(
                        &claim,
                        None,
                        &|workspace| f.authority(&f.a, workspace),
                        reject,
                    )
                })
                .is_err()
        );
        assert!(f.work(&message.id).iter().all(|work| work.3));
        f.claim(&claim).unwrap();

        let stale = ChannelClaim {
            receiver_id: "replaced-receiver",
            ..f.wake_claim(outcome, generation)
        };
        assert!(
            !f.settle(&stale, "accepted", None, || unreachable!())
                .unwrap()
        );
        assert!(f.settle(&claim, outcome, reason, reject).is_err());
        assert_eq!(f.wake_record(claim.batch_id), (false, None, None));
        assert!(f.settle(&claim, outcome, reason, || Ok(())).unwrap());
        let stored = (false, Some(outcome.into()), reason.map(str::to_owned));
        assert_eq!(f.wake_record(claim.batch_id), stored);
        assert!(
            !f.settle(&claim, "unknown", Some("duplicate"), || unreachable!())
                .unwrap()
        );
        assert_eq!(f.wake_record(claim.batch_id), stored);
    }

    let late = ChannelClaim {
        deadline: 0,
        ..f.wake_claim("expired", 4)
    };
    f.request(send(&channel, post("expired"))).unwrap();
    f.claim(&late).unwrap();
    assert!(!f.wake_current(&late));
    assert!(!f.settle(&late, "accepted", None, || Ok(())).unwrap());
    assert_eq!(
        f.wake_record(late.batch_id),
        (
            false,
            Some("unknown".into()),
            Some("native confirmation deadline elapsed".into())
        )
    );
}

#[test]
fn user_roster_is_observational_but_scoped_to_workspace_and_channel_members() {
    let f = Fixture::new();
    let id = f.create(
        &f.user,
        WORKSPACE,
        MembershipMode::Explicit,
        vec![f.a.id.clone()],
        quiet(),
    );
    let roster = |workspace_id: &str, channel_id| ChannelRequest::UserRoster {
        workspace_id: workspace_id.into(),
        channel_id,
        after: None,
        limit: MAX_PAGE_LIMIT,
    };
    let read_only = |workspace: &str| {
        let mut authority = f.authority(&f.user, workspace)?;
        authority.writable = false;
        Ok(authority)
    };
    let observe = |request| f.engine.request(request, read_only, |_| true, || false);
    let all = roster(WORKSPACE, None);
    assert!(all.is_observational());
    assert!(f.as_actor(&f.a, all.clone()).is_err());
    let ids = |request| {
        let ChannelResponse::UserRoster { participants, .. } = observe(request).unwrap() else {
            panic!("expected roster");
        };
        participants
            .into_iter()
            .map(|entry| entry.participant.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(all),
        [f.a.id.clone(), f.b.id.clone(), f.user.id.clone()]
    );
    assert_eq!(
        ids(roster(WORKSPACE, Some(id.clone()))),
        [f.a.id.clone(), f.user.id.clone()]
    );
    assert!(observe(roster(OTHER_WORKSPACE, Some(id.clone()))).is_err());

    let mut body = post("forged-unselected-agent");
    body.mentions.push(f.b.id.clone());
    let request = send_user(
        &id,
        body,
        vec![ChannelMentionBinding {
            participant_id: f.b.id.clone(),
            launch_id: "launch-b".into(),
            binding_generation: 1,
        }],
    );
    assert!(!request.is_observational());
    assert!(f.as_actor(&f.a, request.clone()).is_err());
    let error = f.request(request).unwrap_err().to_string();
    assert!(error.contains("left the channel"), "{error}");
}

#[test]
fn durable_history_recovery_and_atomic_commit_failure() {
    let f = Fixture::new();
    let id = f.wide(ChannelSettings::default());
    f.sql(
        "CREATE TABLE injected_parent(id INTEGER PRIMARY KEY);
         CREATE TABLE injected_child(id INTEGER REFERENCES injected_parent(id) DEFERRABLE INITIALLY DEFERRED);
         CREATE TRIGGER inject_commit_failure AFTER INSERT ON notification_work BEGIN INSERT INTO injected_child VALUES(1); END;",
    );
    let attachment = uploaded(f.request(upload(&id, png())).unwrap());
    let mut initial = post("commit-fails");
    initial.attachments.push(attachment.id);
    let source = Box::new(ChannelSource {
        channel_id: ChannelId("unknown-source-channel".into()),
        message_id: MessageId("unknown-source-post".into()),
    });
    initial.source = Some(source.clone());
    assert!(f.request(send(&id, initial.clone())).is_err());
    assert_eq!(f.staged_bytes(), u64::from(attachment.byte_len));
    assert_eq!(
        f.list(&f.user)
            .into_iter()
            .find(|c| c.id == id)
            .unwrap()
            .last_sequence,
        0
    );
    assert_eq!(
        f.request(messages(&id, None, 1)).unwrap(),
        ChannelResponse::History {
            supports_attachment_spans: false,
            messages: Vec::new(),
            next_before: None,
            next_after: None,
            cursor: ChannelCursor {
                channel_id: id.clone(),
                sequence: 0
            },
        }
    );
    assert!(matches!(
        f.request(subscribe(&id, Some(0), 1, 0)).unwrap(),
        ChannelResponse::Changes {
            cursor: ChannelCursor { sequence: 0, .. },
            ..
        }
    ));
    f.sql("DROP TRIGGER inject_commit_failure");
    let accepted = f.request(send(&id, initial.clone())).unwrap();
    assert_eq!(f.staged_bytes(), 0);
    let message = posted(accepted.clone());
    assert_eq!(message.sequence, 1);
    assert_eq!(f.work(&message.id).len(), 2);
    f.request(mark(&id, 1)).unwrap();

    let Fixture {
        root, engine, user, ..
    } = f;
    drop(engine);
    let recovered = ChannelEngine::new(root.path().to_owned());
    let run = |request| {
        recovered.request(
            request,
            |_| {
                Ok(ChannelAuthority {
                    author_harness: None,
                    author_model: None,
                    actor: user.clone(),
                    launch_id: None,
                    writable: true,
                    workspace_open: true,
                    workspace_name: None,
                    participants: Vec::new(),
                })
            },
            |_| true,
            || false,
        )
    };
    assert_eq!(run(send(&id, initial.clone())).unwrap(), accepted);
    let mut changed = initial.clone();
    changed.source.as_mut().unwrap().message_id = MessageId("different-source-post".into());
    assert!(run(send(&id, changed)).is_err());
    let ChannelResponse::Message { message: actual } = run(ChannelRequest::Read {
        supports_attachment_spans: false,
        supports_events: false,
        supports_questions: false,
        supports_file_attachments: true,
        channel_id: id.clone(),
        message_id: message.id.clone(),
    })
    .unwrap() else {
        panic!("read reply")
    };
    assert_eq!(actual.message.source, Some(source));
    assert_eq!((actual.message, actual.text), (message, initial.text));
    assert_eq!(
        run(mark(&id, 0)).unwrap(),
        ChannelResponse::ReadPosition { through: 1 }
    );
    let pending = recovered
        .with_store(|store| {
            Ok(store.connection.query_row(
                "SELECT count(*) FROM notification_work WHERE pending=1",
                [],
                |r| r.get::<_, u64>(0),
            )?)
        })
        .unwrap();
    assert_eq!(pending, 0);
}

#[test]
fn recovery_preserves_explicit_membership_and_author_snapshot_not_display_name_authority() {
    let f = Fixture::new();
    let id = f.create(
        &f.user,
        WORKSPACE,
        MembershipMode::Explicit,
        vec![f.a.id.clone()],
        quiet(),
    );
    let original = post("recovered");
    let accepted = f.as_actor(&f.a, send(&id, original.clone())).unwrap();
    let previous = posted(accepted.clone());
    let Fixture {
        root,
        engine,
        mut a,
        b,
        ..
    } = f;
    drop(engine);
    let recovered = ChannelEngine::new(root.path().to_owned());
    let run = |actor: &Participant, writable, request| {
        recovered.request(
            request,
            |_| {
                Ok(ChannelAuthority {
                    author_harness: None,
                    author_model: None,
                    actor: actor.clone(),
                    launch_id: None,
                    writable,
                    workspace_open: true,
                    workspace_name: None,
                    participants: Vec::new(),
                })
            },
            |_| true,
            || false,
        )
    };
    assert!(run(&b, true, messages(&id, None, 1)).is_err());
    a.display_name = "New label".into();
    assert!(
        matches!(run(&a, false, messages(&id, None, 1)).unwrap(), ChannelResponse::History { messages, .. } if messages.len() == 1 && messages[0].message == previous)
    );
    assert_eq!(run(&a, false, send(&id, original)).unwrap(), accepted);
    assert!(run(&a, false, send(&id, post("read-only"))).is_err());
    assert!(run(&a, false, mark(&id, 1)).is_err());
    let latest = posted(run(&a, true, send(&id, post("renamed"))).unwrap());
    assert_eq!(latest.author, a);
    assert_eq!(latest.sequence, 2);
}

#[test]
fn retry_conflicts_are_scoped_to_authenticated_sender_and_exact_request() {
    let f = Fixture::new();
    let id = f.wide(quiet());
    let other = f.create(
        &f.user,
        OTHER_WORKSPACE,
        MembershipMode::WorkspaceWide,
        Vec::new(),
        quiet(),
    );
    let original = post("retry");
    f.request(send(&id, original.clone())).unwrap();
    assert!(f.request(send(&other, original.clone())).is_err());
    let mut conflict = original.clone();
    conflict.text.push('!');
    assert!(f.request(send(&id, conflict)).is_err());
    let mut conflict = original.clone();
    conflict.intent = PostIntent::Report;
    assert!(f.request(send(&id, conflict)).is_err());
    let other_sender = posted(f.as_actor(&f.a, send(&id, original)).unwrap());
    assert_eq!(other_sender.sequence, 2);
    assert_eq!(other_sender.author.id, f.a.id);
}

#[test]
fn version_nineteen_migration_keeps_legacy_fingerprints_and_receipts() {
    use sha2::{Digest, Sha256};

    let f = Fixture::new();
    let id = f.wide(quiet());
    let legacy = concat!(
        r#"{"idempotency_key":"legacy","text":"a post quoting @Coordinator","#,
        r#""intent":"note","mentions":[],"reply_to":null,"attachments":[]}"#
    );
    let accepted = f.request(send(&id, post("legacy"))).unwrap();
    assert!(matches!(
        &accepted,
        ChannelResponse::Posted {
            reply_ack: None,
            ..
        }
    ));
    let (fingerprint, span_type): (Vec<u8>, Option<String>) = f
        .engine
        .with_store(|store| {
            Ok(store.connection.query_row(
                "SELECT fingerprint,json_type(summary,'$.mention_spans') FROM posts WHERE id=?1",
                [posted(accepted.clone()).id.as_ref()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .unwrap();
    let expected: [u8; 32] = Sha256::digest(legacy.as_bytes()).into();
    assert_eq!(fingerprint.as_slice(), expected.as_slice());
    assert_eq!(span_type, None);

    let post_layout = |f: &Fixture| {
        f.engine
            .with_store(|store| {
                Ok(store.connection.query_row(
                    "SELECT rootpage,(SELECT count(*) FROM pragma_table_info('posts'))
                     FROM sqlite_schema WHERE name='posts'",
                    [],
                    |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u64>(1)?)),
                )?)
            })
            .unwrap()
    };
    let original_layout = post_layout(&f);
    f.sql(
        "DROP TABLE post_reply_acks;
         PRAGMA user_version=19;",
    );
    let f = f.reopen();
    let old_post = serde_json::from_str(legacy).unwrap();
    assert_eq!(f.request(send(&id, old_post)).unwrap(), accepted);
    assert_eq!(post_layout(&f), original_layout);
    assert_eq!(f.reply_ack_receipt_count(), 0);
}

#[test]
fn user_mention_spans_require_targets_and_retain_ordered_snapshots() {
    let mut f = Fixture::new();
    let id = f.create(
        &f.user,
        WORKSPACE,
        MembershipMode::Explicit,
        vec![f.b.id.clone()],
        ChannelSettings {
            user_wake: WakePolicy::AddressedOnly,
            ..quiet()
        },
    );
    let binding = ChannelMentionBinding {
        participant_id: f.b.id.clone(),
        launch_id: "launch-b".into(),
        binding_generation: 1,
    };
    let text = "é @東京 + @user + @東京";
    let targets = [(3, 10, &f.b), (13, 18, &f.user), (21, 28, &f.b)];
    let post = ChannelPost {
        text: text.into(),
        mentions: vec![f.user.id.clone(), f.b.id.clone()],
        mention_spans: targets
            .iter()
            .map(|&(start, end, target)| ChannelMentionSpan {
                start,
                end,
                participant_id: target.id.clone(),
            })
            .collect(),
        ..post("annotated")
    };
    let request = |post| send_user(&id, post, vec![binding.clone()]);
    let mut invalid = post.clone();
    invalid.mention_spans[0].participant_id = f.a.id.clone();
    let error = f.request(request(invalid)).unwrap_err().to_string();
    assert!(error.contains("does not reference an addressed participant"));
    let mut invalid = post.clone();
    invalid.mention_spans[0].start = 1;
    let error = f.request(request(invalid)).unwrap_err().to_string();
    assert!(error.contains("splits a UTF-8 character"));

    let accepted = f.request(request(post.clone())).unwrap();
    let summary = posted(accepted.clone());
    assert_eq!(summary.sequence, 1);
    assert_eq!(
        summary.mention_spans,
        targets.map(|(start, end, target)| ChannelResolvedMentionSpan {
            start,
            end,
            participant: target.clone(),
        })
    );
    assert_eq!(
        f.work(&summary.id),
        [(f.b.id.0.clone(), Some("launch-b".into()), true, true)]
    );

    let mut conflict = post.clone();
    conflict.mention_spans[0].start = 4;
    let error = f.request(request(conflict)).unwrap_err().to_string();
    assert!(error.contains("conflicts with an existing retry key"));
    f.b.display_name = "Renamed after commit".into();
    f.request(ChannelRequest::SetMembership {
        channel_id: id.clone(),
        membership: MembershipMode::Explicit,
        members: Vec::new(),
    })
    .unwrap();
    f.engine = ChannelEngine::new(f.root.path().to_owned());

    assert_eq!(f.request(request(post.clone())).unwrap(), accepted);
    let mut stale = post;
    stale.idempotency_key = "fresh-key".into();
    let error = f.request(request(stale)).unwrap_err().to_string();
    assert_eq!(error, super::STALE_USER_MENTION);
    assert!(
        matches!(f.request(messages(&id, None, 8)).unwrap(), ChannelResponse::History { messages, .. }
            if messages.len() == 1 && messages[0].message == summary && messages[0].text == text)
    );
}

#[test]
fn attachments_are_validated_immutable_channel_resources_in_archives() {
    let f = Fixture::new();
    let id = f.create(
        &f.user,
        WORKSPACE,
        MembershipMode::Explicit,
        vec![f.a.id.clone()],
        quiet(),
    );
    let other = f.create(
        &f.user,
        OTHER_WORKSPACE,
        MembershipMode::Explicit,
        Vec::new(),
        quiet(),
    );
    let sample = png();
    assert!(
        f.request(upload(&id, sample[..sample.len() - 8].to_vec()))
            .is_err()
    );
    let ChannelResponse::AttachmentUploaded { attachment } =
        f.as_actor(&f.a, upload(&id, sample.clone())).unwrap()
    else {
        panic!("attachment upload reply")
    };
    let fetch = |id: &ChannelId| ChannelRequest::GetAttachment {
        channel_id: id.clone(),
        attachment_id: attachment.id.clone(),
    };
    assert!(f.as_actor(&f.b, fetch(&id)).is_err());
    assert!(f.request(fetch(&other)).is_err());
    let mut attached = post("attachment");
    attached.attachments.push(attachment.id.clone());
    assert!(f.request(send(&other, attached.clone())).is_err());
    let message = posted(f.request(send(&id, attached)).unwrap());
    assert_eq!(message.attachments, std::slice::from_ref(&attachment.id));
    let mut wrong_reply = post("bad-reply");
    wrong_reply.reply_to = Some(message.id.clone());
    assert!(f.request(send(&other, wrong_reply)).is_err());
    f.request(ChannelRequest::SetMembership {
        channel_id: id.clone(),
        membership: MembershipMode::Explicit,
        members: Vec::new(),
    })
    .unwrap();
    assert!(f.as_actor(&f.a, fetch(&id)).is_err());

    let Fixture {
        root, engine, user, ..
    } = f;
    drop(engine);
    let recovered = ChannelEngine::new(root.path().to_owned());
    let run = |request| {
        recovered.request(
            request,
            |workspace| {
                assert_eq!(workspace, WORKSPACE);
                Ok(ChannelAuthority {
                    author_harness: None,
                    author_model: None,
                    actor: user.clone(),
                    launch_id: None,
                    writable: true,
                    workspace_open: false,
                    workspace_name: None,
                    participants: Vec::new(),
                })
            },
            |_| false,
            || false,
        )
    };
    let fetched = run(fetch(&id)).unwrap();
    assert_eq!(
        fetched,
        ChannelResponse::Attachment {
            attachment: attachment.clone(),
            bytes: sample.into()
        }
    );
    assert!(run(send(&id, post("closed"))).is_err());
    assert!(
        matches!(run(messages(&id, None, 1)).unwrap(), ChannelResponse::History { messages, .. }
            if messages.len() == 1 && messages[0].message == message && messages[0].attachments == [attachment.clone()])
    );
    let response = run(ChannelRequest::Read {
        supports_attachment_spans: false,
        supports_events: false,
        supports_questions: false,
        supports_file_attachments: true,
        channel_id: id,
        message_id: message.id.clone(),
    })
    .unwrap();
    assert!(
        matches!(response, ChannelResponse::Message { message: actual }
        if actual.message == message && actual.attachments == [attachment])
    );
}

#[test]
fn thumbnails_use_current_read_authority_for_legacy_and_bulk_pngs() {
    use sha2::{Digest, Sha256};
    use std::io::{Cursor, Write};

    let f = Fixture::new();
    let channel = f.create(
        &f.user,
        WORKSPACE,
        MembershipMode::Explicit,
        vec![f.a.id.clone()],
        quiet(),
    );
    let other = f.create(
        &f.user,
        OTHER_WORKSPACE,
        MembershipMode::WorkspaceWide,
        Vec::new(),
        quiet(),
    );
    let original = png();
    let legacy = uploaded(f.request(upload(&channel, original.clone())).unwrap());
    let access = super::FileAccess {
        principal: f.user.id.as_ref(),
        workspace: None,
        admit: &|workspace| f.authority(&f.user, workspace),
        cancelled: &|| false,
    };
    let publish = |name: &str, mime_type: &str, source: &[u8], download_only| {
        let super::FileUploadStart::Write(mut file) = f
            .engine
            .begin_file(
                &access,
                &channel,
                name,
                AttachmentFileSpec {
                    display_name: name.into(),
                    mime_type: mime_type.into(),
                    byte_len: source.len() as u64,
                    download_only,
                    alt_text: None,
                },
            )
            .unwrap()
        else {
            panic!("a fresh upload must have a writer");
        };
        file.write_all(source).unwrap();
        f.engine
            .finish_file(&access, file, &format!("{:x}", Sha256::digest(source)))
            .unwrap()
    };
    let bulk = publish("valid.png", "image/png", &original, false);
    let corrupt = publish(
        "broken.png",
        "image/png",
        &original[..original.len() - 8],
        false,
    );
    let active = publish("launcher.png", "image/png", b"#!/bin/sh\nexit\n", false);
    let non_png = publish("png-with-jpeg-label.jpg", "image/jpeg", &original, false);
    let opted_out = publish("opted-out.png", "image/png", &original, true);
    let preview = |channel: &ChannelId, attachment_id: &AttachmentId| {
        ChannelRequest::GetAttachmentThumbnail {
            channel_id: channel.clone(),
            attachment_id: attachment_id.clone(),
        }
    };
    let read_as = |actor: &Participant, request| {
        let launch = if actor.id == f.a.id {
            "launch-a"
        } else {
            "launch-b"
        };
        f.engine
            .request_routed(
                request,
                |workspace, _| f.authority(actor, workspace),
                |_| true,
                || false,
                super::ChannelRoutes {
                    workspace: Some(WORKSPACE),
                    exact_mentions: Some((launch, 1)),
                    publish: &|_| {},
                    binding_live: &|_, _| true,
                    direct_peer: &|_| Ok(None),
                    fence_user_mentions: &|_, _| unreachable!("thumbnail request cannot post"),
                },
            )
            .map(|(response, _)| response)
    };

    assert!(read_as(&f.a, preview(&channel, &bulk.id)).is_err());
    let expired_legacy = uploaded(f.request(upload(&channel, original.clone())).unwrap());
    let expired_bulk = publish("expired.png", "image/png", &original, false);
    f.engine
        .with_store(|store| {
            let admit = |workspace: &str| f.authority(&f.user, workspace);
            store.recheck_thumbnail(&channel, &expired_legacy.id, &admit, None, None, true)?;
            store.recheck_thumbnail(&channel, &expired_bulk.id, &admit, None, None, false)?;
            for (expire, id, legacy) in [
                (
                    "UPDATE staged_attachments SET expires_ms=0 WHERE id=?1",
                    &expired_legacy.id,
                    true,
                ),
                (
                    "UPDATE channel_files SET expires_ms=0 WHERE id=?1",
                    &expired_bulk.id,
                    false,
                ),
            ] {
                store.connection.execute(expire, [id.as_ref()])?;
                assert!(
                    store
                        .recheck_thumbnail(&channel, id, &admit, None, None, legacy)
                        .is_err()
                );
            }
            Ok(())
        })
        .unwrap();
    let mut note = post("thumbnail fixture");
    note.attachments = [&legacy, &bulk, &corrupt, &active, &non_png, &opted_out]
        .into_iter()
        .map(|attachment| attachment.id.clone())
        .collect();
    f.request(send(&channel, note)).unwrap();
    for attachment in [&legacy, &bulk] {
        assert!(read_as(&f.b, preview(&channel, &attachment.id)).is_err());
        assert!(f.request(preview(&other, &attachment.id)).is_err());
        let ChannelResponse::AttachmentThumbnail {
            attachment_id,
            bytes: Some(bytes),
        } = read_as(&f.a, preview(&channel, &attachment.id)).unwrap()
        else {
            panic!("the channel member must receive a thumbnail");
        };
        assert_eq!(attachment_id, attachment.id);
        assert_ne!(&bytes[..], original.as_slice());
        let reader = png::Decoder::new(Cursor::new(bytes)).read_info().unwrap();
        assert_eq!((reader.info().width, reader.info().height), (1, 1));
    }
    f.engine
        .with_store(|store| {
            store.connection.execute(
                "UPDATE channel_files SET stamp=zeroblob(40) WHERE id=?1",
                [bulk.id.as_ref()],
            )?;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        read_as(&f.a, preview(&channel, &bulk.id)).unwrap(),
        ChannelResponse::AttachmentThumbnail {
            attachment_id: bulk.id.clone(),
            bytes: None,
        }
    );
    let materialized = f
        .engine
        .with_store(|store| {
            Ok(store.connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM channel_files WHERE legacy_id=?1)",
                [legacy.id.as_ref()],
                |row| row.get::<_, bool>(0),
            )?)
        })
        .unwrap();
    assert!(!materialized);
    for unavailable in [corrupt, active, non_png, opted_out] {
        assert_eq!(
            read_as(&f.a, preview(&channel, &unavailable.id)).unwrap(),
            ChannelResponse::AttachmentThumbnail {
                attachment_id: unavailable.id,
                bytes: None,
            }
        );
    }
    f.request(ChannelRequest::SetMembership {
        channel_id: channel.clone(),
        membership: MembershipMode::Explicit,
        members: Vec::new(),
    })
    .unwrap();
    assert!(read_as(&f.a, preview(&channel, &bulk.id)).is_err());
}

#[test]
fn history_and_subscription_pages_are_bounded_resumable_and_actor_filtered() {
    let f = Fixture::new();
    let id = f.wide(quiet());
    for i in 0..5 {
        f.request(send(&id, post(&format!("post-{i}")))).unwrap();
    }
    let ChannelResponse::History {
        messages: page,
        next_before,
        next_after: None,
        ..
    } = f.request(messages(&id, None, 2)).unwrap()
    else {
        panic!("history reply")
    };
    assert_eq!(
        page.iter()
            .map(|message| message.message.sequence)
            .collect::<Vec<_>>(),
        [4, 5]
    );
    assert_eq!(next_before, Some(4));
    let ChannelResponse::History {
        messages: page,
        next_before,
        next_after: Some(3),
        ..
    } = f.request(messages(&id, next_before, 2)).unwrap()
    else {
        panic!("history reply")
    };
    assert_eq!(
        page.iter()
            .map(|message| message.message.sequence)
            .collect::<Vec<_>>(),
        [2, 3]
    );
    assert_eq!(next_before, Some(2));

    f.as_actor(&f.a, mark(&id, 3)).unwrap();
    assert!(f.request(mark(&id, 6)).is_err());
    assert_eq!(
        f.as_actor(&f.a, mark(&id, 2)).unwrap(),
        ChannelResponse::ReadPosition { through: 3 }
    );
    let mut page_start = 0;
    let mut observed = Vec::new();
    loop {
        let ChannelResponse::Changes {
            cursor,
            changes,
            more,
            status: ChannelSubscriptionStatus::Active,
        } = f.request(subscribe(&id, Some(page_start), 2, 0)).unwrap()
        else {
            panic!("changes reply")
        };
        assert!(changes.len() <= 2);
        observed.extend(changes);
        page_start = cursor.sequence;
        if !more {
            break;
        }
    }
    assert_eq!(
        observed,
        (1..=5)
            .map(|sequence| ChannelChange {
                sequence,
                kind: ChannelChangeKind::Post,
                message_id: None,
            })
            .collect::<Vec<_>>()
    );
    assert_eq!(page_start, 6);
    assert!(f.request(subscribe(&id, Some(7), 2, 0)).is_err());
    assert!(
        matches!(f.request(subscribe(&id, None, 2, 0)).unwrap(), ChannelResponse::Changes { cursor: ChannelCursor { sequence: 6, .. }, changes, .. } if changes.is_empty())
    );
    assert!(
        matches!(f.as_actor(&f.a, subscribe(&id, Some(5), 2, 0)).unwrap(), ChannelResponse::Changes { changes, .. } if changes == [ChannelChange { sequence: 6, kind: ChannelChangeKind::ReadPosition, message_id: None }])
    );
}

#[test]
fn subscription_commit_revocation_and_capacity_do_not_depend_on_slow_consumers() {
    let f = Fixture::new();
    let id = f.create(
        &f.user,
        WORKSPACE,
        MembershipMode::Explicit,
        vec![f.a.id.clone()],
        quiet(),
    );
    thread::scope(|scope| {
        let (observed, ready) = crossbeam_channel::bounded(0);
        let (completed, result) = crossbeam_channel::bounded(1);
        let (fixture, channel) = (&f, &id);
        scope.spawn(move || {
            let sampled = Cell::new(false);
            let signalled = Cell::new(false);
            completed
                .send(fixture.engine.request(
                    subscribe(channel, Some(0), 1, MAX_WAIT_MS),
                    |workspace| {
                        sampled.set(true);
                        fixture.authority(&fixture.a, workspace)
                    },
                    |_| true,
                    || {
                        // After the empty store observation, just before waiting for a commit.
                        if sampled.get() && !signalled.replace(true) {
                            observed.send(()).unwrap();
                        }
                        false
                    },
                ))
                .unwrap();
        });
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        f.request(send(&id, post("race"))).unwrap();
        // A final re-observation at MAX_WAIT_MS also sees the commit; it is too late.
        let response = result
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        assert!(
            matches!(response, ChannelResponse::Changes { changes, .. } if changes == [ChannelChange { sequence: 1, kind: ChannelChangeKind::Post, message_id: None }])
        );
    });
    thread::scope(|scope| {
        let (observed, ready) = crossbeam_channel::bounded(MAX_SUBSCRIBERS);
        let mut waiters = Vec::with_capacity(MAX_SUBSCRIBERS);
        for _ in 0..MAX_SUBSCRIBERS {
            let (f, id, observed) = (&f, &id, observed.clone());
            waiters.push(scope.spawn(move || {
                let signalled = AtomicBool::new(false);
                f.engine.request(
                    subscribe(id, Some(1), 1, MAX_WAIT_MS),
                    |workspace| {
                        if !signalled.swap(true, Ordering::Relaxed) {
                            observed.send(()).unwrap();
                        }
                        f.authority(&f.a, workspace)
                    },
                    |_| true,
                    || false,
                )
            }));
        }
        for _ in 0..MAX_SUBSCRIBERS {
            ready.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        let busy = f.request(subscribe(&id, Some(1), 1, 0)).unwrap_err();
        assert!(busy.to_string().contains("capacity"));
        f.request(ChannelRequest::SetMembership {
            channel_id: id.clone(),
            membership: MembershipMode::Explicit,
            members: Vec::new(),
        })
        .unwrap();
        for waiter in waiters {
            assert!(
                matches!(waiter.join().unwrap().unwrap(), ChannelResponse::Changes {
                cursor: ChannelCursor { sequence: 1, .. },
                changes,
                more: false,
                status: ChannelSubscriptionStatus::Closed,
            } if changes.is_empty())
            );
        }
    });
    assert!(
        matches!(f.request(subscribe(&id, Some(1), 1, 0)).unwrap(), ChannelResponse::Changes { changes, .. } if changes == [ChannelChange { sequence: 2, kind: ChannelChangeKind::Membership, message_id: None }])
    );
    let cancelled = AtomicBool::new(false);
    thread::scope(|scope| {
        let (observed, ready) = crossbeam_channel::bounded(1);
        let (fixture, channel, disconnected) = (&f, &id, &cancelled);
        let waiter = scope.spawn(move || {
            fixture.engine.request(
                subscribe(channel, Some(2), 1, MAX_WAIT_MS),
                |workspace| {
                    observed.send(()).unwrap();
                    fixture.authority(&fixture.user, workspace)
                },
                |_| true,
                || disconnected.load(Ordering::Acquire),
            )
        });
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        cancelled.store(true, Ordering::Release);
        assert!(
            matches!(waiter.join().unwrap().unwrap(), ChannelResponse::Changes {
            cursor: ChannelCursor { sequence: 2, .. },
            changes,
            more: false,
            status: ChannelSubscriptionStatus::Closed,
        } if changes.is_empty())
        );
    });
}

#[test]
fn full_notification_queue_rejects_only_new_work_and_keeps_accepted_history() {
    let f = Fixture::new();
    let id = f.wide(ChannelSettings::default());
    let first = post("accepted");
    let accepted = f.request(send(&id, first.clone())).unwrap();
    f.sql(
        "WITH RECURSIVE fill(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM fill WHERE x<4094)
         INSERT INTO notification_work(channel_id,message_id,participant_id,launch_id,addressed)
         SELECT p.channel_id,p.id,'extra-'||x,'extra-launch-'||x,0 FROM fill CROSS JOIN posts p;",
    );
    assert_eq!(f.request(send(&id, first)).unwrap(), accepted);
    assert!(
        f.request(send(&id, post("overload")))
            .unwrap_err()
            .to_string()
            .contains("capacity")
    );
    assert_eq!(
        f.list(&f.user)
            .into_iter()
            .find(|c| c.id == id)
            .unwrap()
            .last_sequence,
        1
    );
    f.request(ChannelRequest::SetSettings {
        channel_id: id.clone(),
        settings: quiet(),
    })
    .unwrap();
    assert_eq!(
        posted(f.request(send(&id, post("overload"))).unwrap()).sequence,
        2
    );
}

#[test]
fn lazy_store_rejects_unsafe_main_file_and_sidecars() {
    let f = Fixture::new();
    let path = f.root.path().join("channels.sqlite3");
    let sidecar = f.root.path().join("channels.sqlite3-journal");
    let external = tempfile::NamedTempFile::new().unwrap();
    assert!(!path.exists());
    symlink(external.path(), &path).unwrap();
    let list = || ChannelRequest::List {
        workspace_id: WORKSPACE.into(),
        after: None,
        limit: 1,
    };
    assert!(f.request(list()).is_err());
    fs::remove_file(&path).unwrap();
    fs::hard_link(external.path(), &path).unwrap();
    assert!(f.request(list()).is_err());
    fs::remove_file(&path).unwrap();
    symlink(external.path(), &sidecar).unwrap();
    assert!(f.request(list()).is_err());
    assert_eq!(external.as_file().metadata().unwrap().len(), 0);
    fs::remove_file(&sidecar).unwrap();
    assert!(f.request(list()).is_ok());
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
}

#[test]
fn retained_archive_discovery_and_membership_do_not_depend_on_live_roster() {
    let f = Fixture::new();
    let id = f.create(
        &f.user,
        WORKSPACE,
        MembershipMode::Explicit,
        vec![f.a.id.clone(), f.b.id.clone()],
        quiet(),
    );
    f.create(
        &f.user,
        OTHER_WORKSPACE,
        MembershipMode::WorkspaceWide,
        Vec::new(),
        quiet(),
    );
    let run = |actor: &Participant, request, close_both: bool| {
        f.engine.request(
            request,
            |workspace| {
                let mut authority = f.authority(actor, workspace)?;
                authority.workspace_open = workspace == OTHER_WORKSPACE && !close_both;
                authority.participants.clear();
                Ok(authority)
            },
            |workspace| workspace == OTHER_WORKSPACE && !close_both,
            || false,
        )
    };
    let archives = |after| ChannelRequest::ListArchivedWorkspaces { after, limit: 1 };
    assert_eq!(
        run(&f.user, archives(None), false).unwrap(),
        ChannelResponse::ArchivedWorkspaces {
            workspace_ids: vec![WORKSPACE.into()],
            next_after: Some(WORKSPACE.into()),
        }
    );
    assert_eq!(
        run(&f.user, archives(Some(WORKSPACE.into())), false).unwrap(),
        ChannelResponse::ArchivedWorkspaces {
            workspace_ids: Vec::new(),
            next_after: None,
        }
    );
    assert_eq!(
        run(&f.user, archives(None), true).unwrap(),
        ChannelResponse::ArchivedWorkspaces {
            workspace_ids: vec![WORKSPACE.into()],
            next_after: Some(WORKSPACE.into()),
        }
    );
    assert_eq!(
        run(&f.user, archives(Some(WORKSPACE.into())), true).unwrap(),
        ChannelResponse::ArchivedWorkspaces {
            workspace_ids: vec![OTHER_WORKSPACE.into()],
            next_after: None,
        }
    );
    assert_eq!(
        run(&f.a, archives(None), true).unwrap(),
        ChannelResponse::ArchivedWorkspaces {
            workspace_ids: Vec::new(),
            next_after: None
        }
    );
    let list = |workspace_id: &str| ChannelRequest::List {
        workspace_id: workspace_id.into(),
        after: None,
        limit: 8,
    };
    assert!(run(&f.user, list("not-retained"), true).is_err());
    assert!(run(&f.a, list(WORKSPACE), true).is_err());
    assert!(matches!(
        run(&f.user, list(WORKSPACE), true).unwrap(),
        ChannelResponse::Listed { channels, next_after: None } if channels.iter().any(|channel| channel.id == id)
    ));
    assert_eq!(
        run(
            &f.user,
            ChannelRequest::ListMembers {
                channel_id: id.clone(),
                after: None,
                limit: 1,
            },
            true
        )
        .unwrap(),
        ChannelResponse::Members {
            participants: Vec::new(),
            next_after: None
        }
    );
    let explicit = |after| ChannelRequest::ListExplicitMembers {
        channel_id: id.clone(),
        after,
        limit: 1,
    };
    assert_eq!(
        run(&f.user, explicit(None), true).unwrap(),
        ChannelResponse::ExplicitMembers {
            members: vec![f.a.id.clone()],
            next_after: Some(f.a.id.clone()),
        }
    );
    assert_eq!(
        run(&f.user, explicit(Some(f.a.id.clone())), true).unwrap(),
        ChannelResponse::ExplicitMembers {
            members: vec![f.b.id.clone()],
            next_after: None
        }
    );
    assert!(run(&f.a, explicit(None), true).is_err());
}

#[test]
fn archive_scan_is_bounded_and_continues_after_empty_pages_without_agent_disclosure() {
    let f = Fixture::new();
    f.engine
        .with_store(|store| {
            store.connection.execute(
                "WITH RECURSIVE candidates(i) AS (
                     VALUES(0) UNION ALL SELECT i+1 FROM candidates WHERE i<?1
                 )
                 INSERT INTO channels(id,workspace_id,name,workspace_wide,settings)
                 SELECT printf('first-%03d',i),printf('workspace-%03d',i),'first',1,?2 FROM candidates
                 UNION ALL
                 SELECT printf('second-%03d',i),printf('workspace-%03d',i),'second',1,?2 FROM candidates",
                rusqlite::params![MAX_ARCHIVE_CANDIDATES, serde_json::to_string(&quiet())?],
            )?;
            Ok(())
        })
        .unwrap();
    let archived = format!("workspace-{MAX_ARCHIVE_CANDIDATES:03}");
    let last_examined = format!("workspace-{:03}", MAX_ARCHIVE_CANDIDATES - 1);
    let examined = Cell::new(0);
    let open = |workspace: &str| workspace != archived;
    let run = |actor: &Participant, after| {
        f.engine
            .request(
                ChannelRequest::ListArchivedWorkspaces {
                    after,
                    limit: MAX_PAGE_LIMIT,
                },
                |workspace| {
                    examined.set(examined.get() + 1);
                    Ok(ChannelAuthority {
                        author_harness: None,
                        author_model: None,
                        actor: actor.clone(),
                        launch_id: None,
                        writable: false,
                        workspace_open: open(workspace),
                        workspace_name: None,
                        participants: Vec::new(),
                    })
                },
                open,
                || false,
            )
            .unwrap()
    };
    assert_eq!(
        run(&f.user, None),
        ChannelResponse::ArchivedWorkspaces {
            workspace_ids: Vec::new(),
            next_after: Some(last_examined.clone()),
        }
    );
    assert_eq!(examined.replace(0), MAX_ARCHIVE_CANDIDATES);
    assert_eq!(
        run(&f.user, Some(last_examined)),
        ChannelResponse::ArchivedWorkspaces {
            workspace_ids: vec![archived.clone()],
            next_after: None,
        }
    );
    assert_eq!(examined.replace(0), 1);
    assert_eq!(
        run(&f.a, None),
        ChannelResponse::ArchivedWorkspaces {
            workspace_ids: Vec::new(),
            next_after: None,
        }
    );
    assert_eq!(examined.get(), 1);
}

#[test]
fn internal_authority_failures_are_neither_subscription_closure_nor_archive_filtering() {
    let f = Fixture::new();
    let id = f.wide(quiet());
    f.create(
        &f.user,
        OTHER_WORKSPACE,
        MembershipMode::WorkspaceWide,
        Vec::new(),
        quiet(),
    );
    let failure = || std::io::Error::other("registry persistence unavailable");
    let result = f.engine.request(
        subscribe(&id, Some(0), 1, 0),
        |_| Err(failure().into()),
        |_| true,
        || false,
    );
    assert!(result.unwrap_err().is::<std::io::Error>());
    let result = f.engine.request(
        ChannelRequest::ListArchivedWorkspaces {
            after: None,
            limit: 2,
        },
        |workspace| {
            if workspace == OTHER_WORKSPACE {
                return Err(failure().into());
            }
            let mut authority = f.authority(&f.user, workspace)?;
            authority.workspace_open = false;
            Ok(authority)
        },
        |_| false,
        || false,
    );
    assert!(result.unwrap_err().is::<std::io::Error>());
    assert_eq!(
        f.engine
            .request(
                subscribe(&id, Some(0), 1, 0),
                |_| Err(ChannelAccessLost.into()),
                |_| true,
                || false,
            )
            .unwrap(),
        ChannelResponse::Changes {
            cursor: ChannelCursor {
                channel_id: id,
                sequence: 0,
            },
            changes: Vec::new(),
            more: false,
            status: ChannelSubscriptionStatus::Closed,
        }
    );
}

#[test]
fn body_budget_and_cursor_allow_contiguous_forward_catch_up() {
    let f = Fixture::new();
    let id = f.wide(quiet());
    let text = "x".repeat(MAX_POST_BYTES);
    let count = u64::try_from(MAX_HISTORY_BYTES / MAX_POST_BYTES + 4).unwrap();
    for index in 1..=count {
        f.request(send(
            &id,
            ChannelPost {
                text: text.clone(),
                ..post(&format!("large-{index}"))
            },
        ))
        .unwrap();
    }
    f.as_actor(&f.a, mark(&id, count)).unwrap();
    let after = |after| ChannelRequest::History {
        supports_attachment_spans: false,
        supports_events: false,
        supports_questions: false,
        supports_file_attachments: true,
        channel_id: id.clone(),
        before: None,
        after: Some(after),
        limit: MAX_PAGE_LIMIT,
    };
    let mut bound = 0;
    let cursor = loop {
        let ChannelResponse::History {
            messages,
            next_before,
            next_after,
            cursor,
            ..
        } = f.request(after(bound)).unwrap()
        else {
            panic!("history reply")
        };
        assert!(!messages.is_empty());
        assert!(
            messages
                .iter()
                .map(ChannelMessage::content_bytes)
                .sum::<usize>()
                <= MAX_HISTORY_BYTES
        );
        assert_eq!(next_before, (bound > 0).then_some(bound + 1));
        for entry in messages {
            bound += 1;
            assert_eq!(entry.text, text);
            assert_eq!(entry.message.sequence, bound);
        }
        assert_eq!(next_after, (bound < count).then_some(bound));
        assert_eq!(cursor.sequence, count + 1);
        if next_after.is_none() {
            break cursor;
        }
    };
    assert_eq!(bound, count);
    f.request(send(&id, post("after-snapshot"))).unwrap();
    assert_eq!(
        f.request(subscribe(&id, Some(cursor.sequence), MAX_PAGE_LIMIT, 0))
            .unwrap(),
        ChannelResponse::Changes {
            cursor: ChannelCursor {
                channel_id: id,
                sequence: count + 2
            },
            changes: vec![ChannelChange {
                sequence: count + 2,
                kind: ChannelChangeKind::Post,
                message_id: None,
            }],
            more: false,
            status: ChannelSubscriptionStatus::Active,
        }
    );
}

#[test]
fn compact_history_pages_bound_serialized_mention_metadata() {
    let mut f = Fixture::new();
    f.b.display_name = "\\".repeat(MAX_NAME_BYTES);
    let id = f.wide(quiet());
    let count = u64::from(MAX_PAGE_LIMIT);
    for index in 0..count {
        f.as_actor(
            &f.a,
            send(
                &id,
                ChannelPost {
                    text: "x".repeat(MAX_MENTIONS),
                    mentions: vec![f.b.id.clone()],
                    mention_spans: (0..MAX_MENTIONS as u32)
                        .map(|start| ChannelMentionSpan {
                            start,
                            end: start + 1,
                            participant_id: f.b.id.clone(),
                        })
                        .collect(),
                    ..post(&format!("dense-{index}"))
                },
            ),
        )
        .unwrap();
    }

    let mut bound = 0;
    let mut pages = 0;
    loop {
        let page = f
            .engine
            .with_store(|store| {
                store.compact_history(
                    ChannelRequest::History {
                        supports_attachment_spans: false,
                        supports_events: false,
                        supports_questions: false,
                        supports_file_attachments: true,
                        channel_id: id.clone(),
                        before: None,
                        after: Some(bound),
                        limit: MAX_PAGE_LIMIT,
                    },
                    &|workspace| f.authority(&f.a, workspace),
                    Some(WORKSPACE),
                )
            })
            .unwrap();
        pages += 1;
        let summaries = page["messages"].as_array().unwrap();
        assert!(!summaries.is_empty());
        assert!(
            summaries
                .iter()
                .map(|summary| serde_json::to_vec(summary).unwrap().len())
                .sum::<usize>()
                <= MAX_HISTORY_BYTES
        );
        for summary in summaries {
            bound += 1;
            assert_eq!(summary["sequence"], bound);
            assert_eq!(
                summary["mention_spans"].as_array().unwrap().len(),
                MAX_MENTIONS
            );
        }
        assert_eq!(
            page["next_after"].as_u64(),
            (bound < count).then_some(bound)
        );
        if page["next_after"].is_null() {
            break;
        }
    }
    assert_eq!(bound, count);
    assert!(pages > 1);
}

#[test]
fn unauthorized_upload_does_not_decode_and_valid_upload_rechecks_before_insert() {
    let f = Fixture::new();
    let id = f.create(
        &f.user,
        WORKSPACE,
        MembershipMode::Explicit,
        vec![f.a.id.clone()],
        quiet(),
    );
    assert!(
        f.as_actor(&f.b, upload(&id, vec![1]))
            .unwrap_err()
            .is::<ChannelAccessLost>()
    );
    assert!(
        f.as_actor(&f.a, upload(&id, vec![1]))
            .unwrap_err()
            .to_string()
            .contains("PNG")
    );
    let sampled = std::cell::Cell::new(0);
    let error = f
        .engine
        .request(
            upload(&id, png()),
            |workspace| {
                sampled.set(sampled.get() + 1);
                let mut authority = f.authority(&f.a, workspace)?;
                authority.writable = sampled.get() == 1;
                Ok(authority)
            },
            |_| true,
            || false,
        )
        .unwrap_err();
    assert_eq!(sampled.get(), 2);
    assert!(error.to_string().contains("read-only"));
    assert_eq!(
        f.engine
            .with_store(|store| {
                Ok(store
                    .connection
                    .query_row("SELECT count(*) FROM attachments", [], |row| {
                        row.get::<_, u64>(0)
                    })?)
            })
            .unwrap(),
        0
    );
}

#[test]
fn queued_store_admission_observes_poll_deadline_and_cancellation() {
    let f = Fixture::new();
    let id = f.wide(quiet());
    let _writer = f
        .engine
        .acquire_store(std::time::Instant::now(), &|| false)
        .map_err(super::StoreAdmission::into_error)
        .unwrap();
    assert!(
        f.request(subscribe(&id, None, 1, 0))
            .unwrap_err()
            .to_string()
            .contains("store busy")
    );
    let cancelled = AtomicBool::new(false);
    thread::scope(|scope| {
        let (observed, ready) = crossbeam_channel::bounded(1);
        let (completed, result) = crossbeam_channel::bounded(1);
        let (fixture, channel) = (&f, &id);
        let disconnected = &cancelled;
        scope.spawn(move || {
            completed
                .send(fixture.engine.request(
                    messages(channel, None, 1),
                    |_| panic!("cancelled admission reached channel authority"),
                    |_| true,
                    || {
                        let disconnected = disconnected.load(Ordering::Acquire);
                        let _ = observed.try_send(());
                        disconnected
                    },
                ))
                .unwrap();
        });
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        cancelled.store(true, Ordering::Release);
        assert!(
            result
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("cancelled")
        );
    });
}

#[test]
fn close_retires_old_and_racing_work_before_new_capacity_is_used() {
    let f = Fixture::new();
    let old = f.wide(ChannelSettings::default());
    let active = f.create(
        &f.user,
        OTHER_WORKSPACE,
        MembershipMode::WorkspaceWide,
        Vec::new(),
        ChannelSettings::default(),
    );
    let original = post("archived");
    let accepted = f.request(send(&old, original.clone())).unwrap();
    let archived = posted(accepted.clone());
    f.sql(
        "WITH RECURSIVE fill(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM fill WHERE x<4094)
         INSERT INTO notification_work(channel_id,message_id,participant_id,launch_id,addressed)
         SELECT p.channel_id,p.id,'extra-'||x,'extra-launch-'||x,0 FROM fill CROSS JOIN posts p;",
    );
    let active_open = std::cell::Cell::new(true);
    let workspace_open = |workspace: &str| workspace == OTHER_WORKSPACE && active_open.get();
    f.engine.retire_workspace();
    let active_authority = |_: &str| f.authority(&f.user, WORKSPACE);
    let next = posted(
        f.engine
            .request(
                send(&active, post("new-work")),
                active_authority,
                workspace_open,
                || false,
            )
            .unwrap(),
    );
    assert_eq!(next.sequence, 1);
    assert_eq!(f.work(&next.id).iter().filter(|entry| entry.3).count(), 2);
    assert_eq!(
        f.work(&archived.id).iter().filter(|entry| !entry.3).count(),
        4096
    );
    let retry = f
        .engine
        .request(
            send(&old, original),
            |workspace| {
                let mut authority = f.authority(&f.user, workspace)?;
                authority.workspace_open = false;
                Ok(authority)
            },
            workspace_open,
            || false,
        )
        .unwrap();
    assert_eq!(retry, accepted);
    let racing = posted(
        f.engine
            .acquire_store(std::time::Instant::now(), &|| false)
            .map_err(super::StoreAdmission::into_error)
            .unwrap()
            .run(&workspace_open, |store| {
                let (response, changed) = store.request(
                    send(&active, post("racing-close")),
                    |workspace, _| active_authority(workspace),
                    super::ChannelRoutes {
                        workspace: None,
                        exact_mentions: None,
                        publish: &|_| {},
                        binding_live: &|_, _| true,
                        direct_peer: &|_| Ok(None),
                        fence_user_mentions: &|_, _| unreachable!("no selected user mentions"),
                    },
                    None,
                    |store, workspace| {
                        f.engine.flush_retirements(store, &workspace_open)?;
                        let closed = !workspace_open(workspace);
                        // Publish closure after the writer's last capacity fence, before its commit.
                        active_open.set(false);
                        f.engine.retire_workspace();
                        Ok(closed)
                    },
                )?;
                assert!(changed);
                Ok(response)
            })
            .unwrap(),
    );
    assert_eq!(racing.sequence, 2);
    for id in [&racing.id, &next.id] {
        let work = f.work(id);
        assert_eq!(work.len(), 2);
        assert!(work.iter().all(|entry| !entry.3));
    }
}

#[test]
fn workspace_close_wakes_subscription_and_archived_catchup_ends() {
    let f = Fixture::new();
    let id = f.wide(quiet());
    f.request(send(&id, post("before-close-1"))).unwrap();
    f.request(send(&id, post("before-close-2"))).unwrap();
    let open = AtomicBool::new(true);
    let is_open = |_: &str| open.load(Ordering::Acquire);
    let authority = |workspace: &str| {
        let mut authority = f.authority(&f.user, workspace)?;
        authority.workspace_open = is_open(workspace);
        Ok(authority)
    };
    thread::scope(|scope| {
        let (observed, ready) = crossbeam_channel::bounded(1);
        let (completed, result) = crossbeam_channel::bounded(1);
        let (fixture, channel) = (&f, &id);
        scope.spawn(move || {
            completed
                .send(fixture.engine.request(
                    subscribe(channel, Some(2), 1, MAX_WAIT_MS),
                    |workspace| {
                        let sampled = authority(workspace);
                        let _ = observed.try_send(());
                        sampled
                    },
                    is_open,
                    || false,
                ))
                .unwrap();
        });
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        open.store(false, Ordering::Release);
        f.engine.retire_workspace();
        assert_eq!(
            result
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap(),
            ChannelResponse::Changes {
                cursor: ChannelCursor {
                    channel_id: id.clone(),
                    sequence: 2
                },
                changes: Vec::new(),
                more: false,
                status: ChannelSubscriptionStatus::Closed,
            }
        );
    });
    for (from, status, more) in [
        (0, ChannelSubscriptionStatus::Active, true),
        (1, ChannelSubscriptionStatus::Closed, false),
    ] {
        assert_eq!(
            f.engine
                .request(
                    subscribe(&id, Some(from), 1, MAX_WAIT_MS),
                    authority,
                    is_open,
                    || false
                )
                .unwrap(),
            ChannelResponse::Changes {
                cursor: ChannelCursor {
                    channel_id: id.clone(),
                    sequence: from + 1
                },
                changes: vec![ChannelChange {
                    sequence: from + 1,
                    kind: ChannelChangeKind::Post,
                    message_id: None,
                }],
                more,
                status,
            }
        );
    }
}

#[test]
fn visibility_index_migration_preserves_member_access_and_durable_history() {
    let f = Fixture::new();
    let id = f.create(
        &f.user,
        WORKSPACE,
        MembershipMode::Explicit,
        vec![f.a.id.clone()],
        quiet(),
    );
    let original = post("migrated");
    let accepted = f.as_actor(&f.a, send(&id, original.clone())).unwrap();
    f.drop_wake_schema();
    f.sql(
        "DROP INDEX pending_channel_attention;
         DROP TRIGGER catalog_channel_created;
         DROP TRIGGER catalog_channel_updated;
         DROP TABLE catalog_workspaces;
         DROP TABLE catalog_events;
         DROP TABLE catalog_identity;
         DROP TABLE direct_channels;
         DROP INDEX visible_explicit_channels;
         DROP TABLE staged_attachments;
         DROP TABLE attachment_budget;
         DROP INDEX workspace_wide_channels;
         ALTER TABLE members DROP COLUMN workspace_id;
         PRAGMA user_version=1;",
    );
    let f = f.reopen();
    assert!(f.list(&f.a).iter().any(|channel| channel.id == id));
    assert!(!f.list(&f.b).iter().any(|channel| channel.id == id));
    assert_eq!(f.as_actor(&f.a, send(&id, original)).unwrap(), accepted);
}

#[test]
fn version_seven_migration_keeps_history_and_staged_png_but_retires_pending_work() {
    let f = Fixture::new();
    let id = f.wide(waking());
    let original = post("version-seven");
    let accepted = f.request(send(&id, original.clone())).unwrap();
    let message = posted(accepted.clone());
    let bytes = png();
    let staged = uploaded(f.request(upload(&id, bytes.clone())).unwrap());
    let pending = f.work(&message.id);
    assert_eq!(pending.len(), 2);
    assert!(pending.iter().all(|work| work.3));
    // Version 7 had this same history and staging schema, without the wake tables and columns.
    f.drop_wake_schema();
    f.sql("DROP TABLE direct_channels; PRAGMA user_version=7;");

    let f = f.reopen();
    assert_eq!(f.request(send(&id, original)).unwrap(), accepted);
    assert!(matches!(
        f.request(messages(&id, None, 2)).unwrap(),
        ChannelResponse::History { messages, .. } if messages[0].message == message
    ));
    assert_eq!(f.staged_bytes(), u64::from(staged.byte_len));
    assert_eq!(
        f.request(ChannelRequest::GetAttachment {
            channel_id: id.clone(),
            attachment_id: staged.id.clone(),
        })
        .unwrap(),
        ChannelResponse::Attachment {
            attachment: staged.clone(),
            bytes: bytes.into()
        }
    );
    let retired = f.work(&message.id);
    assert_eq!(retired.len(), pending.len());
    assert!(retired.iter().all(|work| !work.3));
    assert!(f.claim(&f.wake_claim("old-work", 1)).is_none());
    let mut next = post("after-migration");
    next.attachments.push(staged.id);
    f.request(send(&id, next)).unwrap();
    assert_eq!(f.staged_bytes(), 0);
    assert_eq!(
        f.claim(&f.wake_claim("fresh-work", 2))
            .unwrap()
            .pending_count,
        1
    );
}

#[test]
fn version_eight_migration_separates_legacy_revocation_from_native_outcomes() {
    let f = Fixture::new();
    let id = f.create(
        &f.user,
        WORKSPACE,
        MembershipMode::Explicit,
        vec![f.a.id.clone()],
        waking(),
    );
    let accepted = f.wake_claim("legacy-accepted", 1);
    f.request(send(&id, post("legacy-accepted"))).unwrap();
    f.claim(&accepted).unwrap();
    assert!(f.settle(&accepted, "accepted", None, || Ok(())).unwrap());

    let revoked = f.wake_claim("legacy-revoked", 2);
    f.request(send(&id, post("legacy-revoked"))).unwrap();
    f.claim(&revoked).unwrap();
    f.sql("UPDATE channel_batches SET outcome='revoked' WHERE id='legacy-revoked';");
    let unresolved = f.wake_claim("legacy-unresolved", 3);
    f.request(send(&id, post("legacy-unresolved"))).unwrap();
    f.claim(&unresolved).unwrap();
    f.request(send(&id, post("legacy-pending"))).unwrap();

    f.restore_legacy_wake_indexes();
    f.sql("DROP TABLE direct_channels; PRAGMA user_version=8;");
    let f = f.reopen();
    assert_eq!(
        f.wake_record("legacy-accepted"),
        (false, Some("accepted".into()), None)
    );
    assert_eq!(
        f.wake_record("legacy-revoked"),
        (true, Some("unknown".into()), None)
    );
    assert_eq!(
        f.wake_record("legacy-unresolved"),
        (false, Some("unknown".into()), None)
    );
    let accepted = f.wake_claim("legacy-accepted", 1);
    assert!(f.wake_lookup(&accepted, None).is_ok());
    let revoked = f.wake_claim("legacy-revoked", 2);
    assert!(
        f.wake_lookup(&revoked, None)
            .unwrap_err()
            .is::<ChannelAccessLost>()
    );
    assert!(
        !f.settle(&revoked, "failed", Some("stale"), || unreachable!())
            .unwrap()
    );
    assert!(f.claim(&f.wake_claim("no-old-work", 4)).is_none());
}

#[test]
fn ordered_version_nine_migration_preserves_revocation_and_native_outcomes() {
    let f = Fixture::new();
    let channel = f.wide(waking());
    let accepted = f.wake_claim("accepted-v9", 1);
    let message = posted(f.request(send(&channel, post("accepted"))).unwrap());
    f.claim(&accepted).unwrap();
    assert!(f.settle(&accepted, "accepted", None, || Ok(())).unwrap());
    let revoked = f.wake_claim("revoked-v9", 2);
    f.request(send(&channel, post("revoked"))).unwrap();
    f.claim(&revoked).unwrap();
    f.sql("UPDATE channel_batches SET revoked=1 WHERE id='revoked-v9';");
    f.request(send(&channel, post("pending"))).unwrap();
    f.drop_delivery_receipt_schema();
    f.sql(
        "DROP TABLE direct_channels;
         DROP TABLE post_reply_acks;
         PRAGMA user_version=9;",
    );

    let f = f.reopen();
    assert_eq!(
        f.wake_record("accepted-v9"),
        (false, Some("accepted".into()), None)
    );
    assert_eq!(
        f.wake_record("revoked-v9"),
        (true, Some("unknown".into()), None)
    );
    let reply = f
        .wake_lookup(&f.wake_claim("accepted-v9", 1), Some(64))
        .unwrap();
    assert_eq!(reply["post"]["message"]["id"], message.id.as_ref());
    assert!(f.claim(&f.wake_claim("no-replay", 3)).is_none());
}

#[test]
fn direct_version_nine_migration_keeps_history_and_uses_the_ordered_queue() {
    let f = Fixture::new();
    let post_to_a = |f: &Fixture, key: &str| {
        let mut direct_post = post(key);
        direct_post.text = key.into();
        let (response, changed) = f
            .engine
            .with_store(|store| {
                store.post_direct(
                    direct_post,
                    f.authority(&f.b, WORKSPACE)?,
                    "launch-a",
                    WORKSPACE,
                    super::ChannelRoutes {
                        workspace: Some(WORKSPACE),
                        exact_mentions: None,
                        publish: &|_| {},
                        binding_live: &|_, _| true,
                        direct_peer: &|_| Ok(None),
                        fence_user_mentions: &|_, _| unreachable!("agent direct post"),
                    },
                    None,
                    || {
                        Ok(WorkspaceParticipant {
                            actor: f.a.clone(),
                            launch_id: Some("launch-a".into()),
                            binding_revision: 1,
                            model: None,
                        })
                    },
                )
            })
            .unwrap();
        assert!(changed);
        response
    };
    let ChannelResponse::Posted {
        channel_id: Some(direct),
        message: old,
        ..
    } = post_to_a(&f, "old-direct")
    else {
        panic!("direct post receipt")
    };
    // Before the cutover, direct delivery was stored only in agent_state.
    f.sql("DELETE FROM notification_work WHERE channel_id IN (SELECT channel_id FROM direct_channels);");
    let shared = f.wide(waking());
    let revoked = f.wake_claim("old-revoked", 1);
    f.request(send(&shared, post("old-revoked"))).unwrap();
    f.claim(&revoked).unwrap();
    f.request(send(&shared, post("old-pending"))).unwrap();
    f.restore_legacy_wake_indexes();
    f.sql(
        "UPDATE channel_batches SET outcome='revoked' WHERE id='old-revoked';
         CREATE TABLE agent_state (singleton INTEGER PRIMARY KEY CHECK(singleton=1), snapshot BLOB NOT NULL) STRICT;
         INSERT INTO agent_state VALUES(1,X'00');
         PRAGMA user_version=9;",
    );

    let f = f.reopen();
    assert!(matches!(
        f.as_actor(&f.a, messages(&direct, None, 2)).unwrap(),
        ChannelResponse::History { messages, .. }
            if messages.len() == 1 && messages[0].message == old && messages[0].text == "old-direct"
    ));
    assert!(
        f.engine
            .with_store(|store| {
                Ok(store.connection.query_row(
                    "SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='agent_state')",
                    [],
                    |row| row.get::<_, bool>(0),
                )?)
            })
            .unwrap()
    );
    assert_eq!(
        f.wake_record("old-revoked"),
        (true, Some("unknown".into()), None)
    );
    assert!(f.claim(&f.wake_claim("no-replay", 2)).is_none());
    f.request(send(&shared, post("new-shared"))).unwrap();
    let ChannelResponse::Posted {
        channel_id: Some(reused),
        message: next,
        ..
    } = post_to_a(&f, "new-direct")
    else {
        panic!("direct post receipt")
    };
    assert_eq!(reused, direct);
    assert_eq!(next.sequence, 2);
    let first_batch = f.claim(&f.wake_claim("new-shared", 3)).unwrap();
    let second_batch = f.claim(&f.wake_claim("new-direct", 4)).unwrap();
    assert_eq!(first_batch.channel_id, shared);
    assert_eq!(second_batch.channel_id, direct);
    assert_eq!(second_batch.addressed_message_id, Some(next.id));
}

#[test]
fn first_direct_post_accepts_descending_pair_and_replays_without_resolving_target() {
    let f = Fixture::new();
    let mut original = post("descending-pair");
    original.mentions = vec![ParticipantId(super::agent_mention_id("launch-b", 1))];
    let send = |resolve_target: fn(&Fixture) -> Result<WorkspaceParticipant>| {
        f.engine
            .with_store(|store| {
                let mut sender = f.authority(&f.b, WORKSPACE)?;
                sender.participants.clear();
                store.post_direct(
                    original.clone(),
                    sender,
                    "launch-a",
                    WORKSPACE,
                    super::ChannelRoutes {
                        workspace: Some(WORKSPACE),
                        exact_mentions: Some(("launch-b", 1)),
                        publish: &|_| {},
                        binding_live: &|_, _| true,
                        direct_peer: &|_| Ok(None),
                        fence_user_mentions: &|_, _| unreachable!("agent direct post"),
                    },
                    None,
                    || resolve_target(&f),
                )
            })
            .unwrap()
    };
    let (receipt, committed) = send(|f| {
        Ok(WorkspaceParticipant {
            actor: f.a.clone(),
            launch_id: Some("launch-a".into()),
            binding_revision: 1,
            model: None,
        })
    });
    assert!(committed);
    let ChannelResponse::Posted {
        channel_id: Some(channel_id),
        message,
        wake_count: 1,
        ..
    } = &receipt
    else {
        panic!("first direct post must queue one wake");
    };
    assert_eq!(message.mentions, std::slice::from_ref(&f.b.id));
    let ChannelResponse::UserRoster { participants, .. } = f
        .request(ChannelRequest::UserRoster {
            workspace_id: WORKSPACE.into(),
            channel_id: Some(channel_id.clone()),
            after: None,
            limit: 10,
        })
        .unwrap()
    else {
        panic!("user must be able to inspect the direct roster");
    };
    assert_eq!(
        participants
            .iter()
            .map(|entry| &entry.participant.id)
            .collect::<Vec<_>>(),
        vec![&f.a.id, &f.b.id, &f.user.id]
    );
    assert_eq!(
        send(|_| anyhow::bail!("recipient has retired")),
        (receipt, false)
    );
}

#[test]
fn legacy_attachment_migration_caps_staged_bytes_and_retains_posted_history() {
    let f = Fixture::new();
    let original = f.wide(quiet());
    let other = f.create(
        &f.user,
        OTHER_WORKSPACE,
        MembershipMode::WorkspaceWide,
        Vec::new(),
        quiet(),
    );
    let sample = png();
    let kept = uploaded(f.request(upload(&original, sample.clone())).unwrap());
    let resumed = uploaded(f.request(upload(&original, sample.clone())).unwrap());
    let mut attached = post("legacy-posted");
    attached.attachments.push(kept.id.clone());
    let message = posted(f.request(send(&original, attached)).unwrap());
    // A legacy store has the full budget plus one extra unreferenced row.
    // Only the two small real PNGs will be fetched or posted.
    f.restore_legacy_wake_indexes();
    f.sql(
        "DROP TABLE staged_attachments;
         DROP TABLE attachment_budget;
         DROP INDEX pending_channel_attention;
         DROP TRIGGER catalog_channel_created;
         DROP TRIGGER catalog_channel_updated;
         DROP TABLE catalog_workspaces;
         DROP TABLE catalog_events;
         DROP TABLE catalog_identity;
         PRAGMA user_version=4;",
    );
    f.engine
        .with_store(|store| {
            store.connection.execute(
                "WITH RECURSIVE fill(n) AS (
                     VALUES(1) UNION ALL SELECT n+1 FROM fill WHERE n<?4
                 )
                 INSERT INTO attachments(id,channel_id,descriptor,bytes)
                 SELECT printf('legacy-%02d',n),?1,'{}',
                        zeroblob(?2-CASE WHEN n=1 THEN ?3 ELSE 0 END) FROM fill
                 UNION ALL SELECT '!legacy-overflow',?1,'{}',zeroblob(1)",
                rusqlite::params![
                    original.as_ref(),
                    MAX_ATTACHMENT_BYTES,
                    resumed.byte_len,
                    MAX_STAGED_BYTES / MAX_ATTACHMENT_BYTES as u64
                ],
            )?;
            Ok(())
        })
        .unwrap();
    let f = f.reopen();
    assert_eq!(f.staged_bytes(), MAX_STAGED_BYTES);
    let fetch =
        |channel_id: &ChannelId, attachment_id: &AttachmentId| ChannelRequest::GetAttachment {
            channel_id: channel_id.clone(),
            attachment_id: attachment_id.clone(),
        };
    assert_eq!(
        f.request(fetch(&original, &kept.id)).unwrap(),
        ChannelResponse::Attachment {
            attachment: kept.clone(),
            bytes: sample.clone().into(),
        }
    );
    assert_eq!(
        f.request(fetch(&original, &resumed.id)).unwrap(),
        ChannelResponse::Attachment {
            attachment: resumed.clone(),
            bytes: sample.clone().into(),
        }
    );
    assert!(
        f.request(upload(&other, sample.clone()))
            .unwrap_err()
            .to_string()
            .contains("capacity")
    );
    let mut attach_resumed = post("legacy-pending");
    attach_resumed.attachments.push(resumed.id);
    f.request(send(&original, attach_resumed)).unwrap();
    assert_eq!(
        f.staged_bytes(),
        MAX_STAGED_BYTES - u64::from(resumed.byte_len)
    );
    let expiring = uploaded(f.request(upload(&other, sample.clone())).unwrap());
    let f = f.reopen();
    assert_eq!(f.staged_bytes(), MAX_STAGED_BYTES);
    assert!(f.request(fetch(&other, &expiring.id)).is_ok());
    f.engine
        .with_store(|store| {
            store.connection.execute(
                "UPDATE staged_attachments SET expires_ms=0 WHERE id=?1",
                [expiring.id.as_ref()],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(f.request(fetch(&other, &expiring.id)).is_err());
    let mut expired_post = post("expired");
    expired_post.attachments.push(expiring.id.clone());
    assert!(f.request(send(&other, expired_post)).is_err());
    f.request(upload(&other, sample)).unwrap();
    assert_eq!(f.staged_bytes(), MAX_STAGED_BYTES);
    f.engine
        .with_store(|store| {
            let removed: u64 = store.connection.query_row(
                "SELECT count(*) FROM attachments WHERE id IN ('!legacy-overflow',?1)",
                [expiring.id.as_ref()],
                |row| row.get(0),
            )?;
            assert_eq!(removed, 0);
            Ok(())
        })
        .unwrap();
    assert!(matches!(
        f.request(messages(&original, None, 2)).unwrap(),
        ChannelResponse::History { messages, .. }
            if messages[0].message == message && messages[0].attachments == [kept]
    ));
}

#[test]
fn upload_reclaims_a_bounded_oldest_first_batch_of_staged_rows() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    f.engine
        .with_store(|store| {
            let tx = store.connection.transaction()?;
            tx.execute(
                "WITH RECURSIVE fill(n) AS (
                     VALUES(0) UNION ALL SELECT n+1 FROM fill WHERE n<?2
                 )
                 INSERT INTO attachments(id,channel_id,descriptor,bytes)
                 SELECT printf('legacy-%03d',n),?1,'{}',zeroblob(1) FROM fill",
                rusqlite::params![channel.as_ref(), MAX_STAGING_RECLAIM + 1],
            )?;
            // Row zero has the latest expiry; ties among the rest use ID order.
            tx.execute_batch(
                "INSERT INTO staged_attachments(id,expires_ms,byte_len)
                 SELECT id,CASE WHEN id='legacy-000' THEN 1 ELSE 0 END,1 FROM attachments;
                 UPDATE attachment_budget SET unposted_bytes=(SELECT count(*) FROM attachments);",
            )?;
            tx.commit()?;
            Ok(())
        })
        .unwrap();
    let first = uploaded(f.request(upload(&channel, png())).unwrap());
    assert_eq!(f.staged_bytes(), u64::from(first.byte_len) + 2);
    let survivors = f
        .engine
        .with_store(|store| {
            let mut statement = store.connection.prepare(
                "SELECT id FROM staged_attachments WHERE expires_ms<=1 ORDER BY expires_ms,id",
            )?;
            Ok(statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap();
    assert_eq!(
        survivors,
        [
            format!("legacy-{:03}", MAX_STAGING_RECLAIM + 1),
            "legacy-000".into(),
        ]
    );
    let second = uploaded(f.request(upload(&channel, png())).unwrap());
    assert_eq!(
        f.staged_bytes(),
        u64::from(first.byte_len + second.byte_len)
    );
}

#[test]
fn catalog_pages_stay_at_their_baseline_and_resume_authoritative_unread() {
    const FIRST_WORKSPACE: &str = "workspace-baseline";
    let f = Fixture::new();
    let id = f.wide(ChannelSettings {
        attention_reports: true,
        ..quiet()
    });
    let report = |key| {
        posted(
            f.as_actor(
                &f.a,
                send(
                    &id,
                    ChannelPost {
                        intent: PostIntent::Report,
                        ..post(key)
                    },
                ),
            )
            .unwrap(),
        )
    };
    let first = report("first report");
    let workspaces = || {
        Ok([FIRST_WORKSPACE.into(), WORKSPACE.into()]
            .into_iter()
            .collect())
    };
    let fetch = |read: CatalogRead<'_>| {
        f.engine
            .catalog_request(read, f.user.id.as_ref(), 1, 0, workspaces, || false)
            .unwrap()
    };
    let ChannelResponse::CatalogSnapshot {
        mut channels,
        cursor,
        mut next_after,
    } = fetch(CatalogRead::Snapshot(None))
    else {
        panic!("expected catalog baseline");
    };
    assert_eq!(channels[0].workspace_id, FIRST_WORKSPACE);
    assert_ne!(channels[0].id, id);
    let channel_created_later = f.create(
        &f.user,
        FIRST_WORKSPACE,
        MembershipMode::WorkspaceWide,
        vec![],
        quiet(),
    );
    f.request(ChannelRequest::MarkRead {
        channel_id: id.clone(),
        through: first.sequence,
    })
    .unwrap();
    let second = report("second report");
    let third = report("third report");
    while let Some(after) = next_after {
        let ChannelResponse::CatalogSnapshot {
            channels: page,
            cursor: same,
            next_after: next,
        } = fetch(CatalogRead::Snapshot(Some(&after)))
        else {
            panic!("expected stable continuation");
        };
        assert_eq!(same, cursor);
        assert_eq!(page.len(), 1);
        channels.extend(page);
        next_after = next;
    }
    assert_eq!(channels.len(), 7);
    assert_eq!(
        channels
            .iter()
            .filter(|c| c.workspace_id == FIRST_WORKSPACE)
            .count(),
        3
    );
    let baseline = channels.iter().find(|c| c.id == id).unwrap();
    assert_eq!(
        (
            baseline.last_sequence,
            baseline.read_through,
            baseline.unread_attention,
            baseline.unread_attention_count
        ),
        (1, 0, true, 1)
    );
    assert!(channels.iter().all(|c| c.id != channel_created_later));

    let mut cursor = cursor;
    let mut created = false;
    loop {
        let ChannelResponse::CatalogChanges {
            changes,
            cursor: next,
            more,
        } = fetch(CatalogRead::Changes(&cursor))
        else {
            panic!("expected catalog catchup");
        };
        assert_eq!(changes.len(), 1);
        assert!(next.sequence > cursor.sequence);
        cursor = next;
        let ChannelCatalogChange::Upsert { channel } = &changes[0] else {
            panic!("expected channel upsert");
        };
        if channel.id == id {
            assert_eq!(
                (
                    channel.last_sequence,
                    channel.read_through,
                    channel.unread_attention,
                    channel.unread_attention_count
                ),
                (third.sequence, 1, true, 2)
            );
        } else {
            assert_eq!(channel.id, channel_created_later);
            created = true;
        }
        if !more {
            break;
        }
    }
    assert!(created);
    f.as_actor(
        &f.a,
        ChannelRequest::MarkRead {
            channel_id: id.clone(),
            through: second.sequence,
        },
    )
    .unwrap();
    assert_eq!(
        fetch(CatalogRead::Changes(&cursor)),
        ChannelResponse::CatalogChanges {
            changes: vec![],
            cursor: cursor.clone(),
            more: false
        }
    );
    f.request(ChannelRequest::MarkRead {
        channel_id: id.clone(),
        through: second.sequence,
    })
    .unwrap();
    let ChannelResponse::CatalogChanges {
        changes,
        cursor: next,
        ..
    } = fetch(CatalogRead::Changes(&cursor))
    else {
        panic!("expected user read update");
    };
    cursor = next;
    assert!(
        matches!(changes.as_slice(), [ChannelCatalogChange::Upsert { channel }]
        if channel.read_through == second.sequence
            && channel.unread_attention
            && channel.unread_attention_count == 1)
    );
    f.request(ChannelRequest::MarkRead {
        channel_id: id,
        through: third.sequence,
    })
    .unwrap();
    let ChannelResponse::CatalogChanges { changes, .. } = fetch(CatalogRead::Changes(&cursor))
    else {
        panic!("expected final user read update");
    };
    assert!(
        matches!(changes.as_slice(), [ChannelCatalogChange::Upsert { channel }]
        if channel.read_through == third.sequence
            && !channel.unread_attention
            && channel.unread_attention_count == 0)
    );
}

#[test]
fn catalog_counts_exact_unread_attention_posts_and_mark_through_clears_only_covered() {
    let f = Fixture::new();
    let id = f.wide(ChannelSettings {
        attention_questions: true,
        ..quiet()
    });
    let workspaces = || Ok([WORKSPACE.into()].into_iter().collect());
    let fetch = |read: CatalogRead<'_>| {
        f.engine
            .catalog_request(read, f.user.id.as_ref(), 8, 0, workspaces, || false)
            .unwrap()
    };
    let ChannelResponse::CatalogSnapshot {
        channels,
        mut cursor,
        ..
    } = fetch(CatalogRead::Snapshot(None))
    else {
        panic!("expected catalog baseline");
    };
    let baseline = channels.iter().find(|channel| channel.id == id).unwrap();
    assert_eq!(
        (
            baseline.last_sequence,
            baseline.read_through,
            baseline.unread_attention,
            baseline.unread_attention_count
        ),
        (0, 0, false, 0)
    );

    let question = |key| {
        posted(
            f.as_actor(
                &f.a,
                send(
                    &id,
                    ChannelPost {
                        intent: PostIntent::Question,
                        ..post(key)
                    },
                ),
            )
            .unwrap(),
        )
    };
    let change = |after: &ChannelCatalogCursor| {
        let ChannelResponse::CatalogChanges {
            changes, cursor, ..
        } = fetch(CatalogRead::Changes(after))
        else {
            panic!("expected catalog changes");
        };
        let [ChannelCatalogChange::Upsert { channel }] = changes.as_slice() else {
            panic!("expected one channel upsert");
        };
        assert_eq!(channel.id, id);
        (cursor, channel.clone())
    };

    let first = question("first question");
    let (next, channel) = change(&cursor);
    cursor = next;
    assert_eq!(
        (
            channel.last_sequence,
            channel.read_through,
            channel.unread_attention,
            channel.unread_attention_count
        ),
        (first.sequence, 0, true, 1)
    );
    let ordinary = posted(f.as_actor(&f.a, send(&id, post("ordinary note"))).unwrap());
    let (next, channel) = change(&cursor);
    cursor = next;
    assert_eq!(
        (
            channel.last_sequence,
            channel.read_through,
            channel.unread_attention,
            channel.unread_attention_count
        ),
        (ordinary.sequence, 0, true, 1)
    );
    let second = question("second question");
    let (next, channel) = change(&cursor);
    cursor = next;
    assert_eq!(
        (
            channel.last_sequence,
            channel.read_through,
            channel.unread_attention,
            channel.unread_attention_count
        ),
        (second.sequence, 0, true, 2)
    );
    let ChannelResponse::Channel { channel } = f
        .request(ChannelRequest::SetSettings {
            channel_id: id.clone(),
            settings: ChannelSettings {
                attention_questions: false,
                ..quiet()
            },
        })
        .unwrap()
    else {
        panic!("expected channel settings reply");
    };
    assert_eq!(
        (
            channel.last_sequence,
            channel.read_through,
            channel.unread_attention,
            channel.unread_attention_count,
            channel.settings.attention_questions
        ),
        (second.sequence, 0, true, 2, false)
    );
    let (next, channel) = change(&cursor);
    cursor = next;
    assert_eq!(
        (
            channel.last_sequence,
            channel.read_through,
            channel.unread_attention,
            channel.unread_attention_count
        ),
        (second.sequence, 0, true, 2)
    );
    let unattended = f
        .as_actor(
            &f.a,
            send(
                &id,
                ChannelPost {
                    intent: PostIntent::Question,
                    ..post("unattended question")
                },
            ),
        )
        .unwrap();
    assert!(matches!(
        unattended,
        ChannelResponse::Posted {
            attention: false,
            ..
        }
    ));
    let unattended = posted(unattended);
    let (next, channel) = change(&cursor);
    cursor = next;
    assert_eq!(
        (
            channel.last_sequence,
            channel.read_through,
            channel.unread_attention,
            channel.unread_attention_count
        ),
        (unattended.sequence, 0, true, 2)
    );
    let own = posted(
        f.request(send(
            &id,
            ChannelPost {
                intent: PostIntent::Question,
                ..post("user question")
            },
        ))
        .unwrap(),
    );
    let (next, channel) = change(&cursor);
    cursor = next;
    assert_eq!(
        (
            channel.last_sequence,
            channel.read_through,
            channel.unread_attention,
            channel.unread_attention_count
        ),
        (own.sequence, 0, true, 2)
    );

    let ChannelResponse::CatalogSnapshot { channels, .. } = fetch(CatalogRead::Snapshot(None))
    else {
        panic!("expected catalog snapshot");
    };
    let channel = channels.iter().find(|channel| channel.id == id).unwrap();
    assert_eq!(
        (
            channel.last_sequence,
            channel.read_through,
            channel.unread_attention,
            channel.unread_attention_count
        ),
        (own.sequence, 0, true, 2)
    );

    f.request(mark(&id, ordinary.sequence)).unwrap();
    let (next, channel) = change(&cursor);
    cursor = next;
    assert_eq!(
        (
            channel.last_sequence,
            channel.read_through,
            channel.unread_attention,
            channel.unread_attention_count
        ),
        (own.sequence, ordinary.sequence, true, 1)
    );
    let ChannelResponse::CatalogSnapshot { channels, .. } = fetch(CatalogRead::Snapshot(None))
    else {
        panic!("expected catalog snapshot");
    };
    let channel = channels.iter().find(|channel| channel.id == id).unwrap();
    assert_eq!(
        (
            channel.last_sequence,
            channel.read_through,
            channel.unread_attention,
            channel.unread_attention_count
        ),
        (own.sequence, ordinary.sequence, true, 1)
    );

    f.request(mark(&id, second.sequence)).unwrap();
    let (_, channel) = change(&cursor);
    assert_eq!(
        (
            channel.last_sequence,
            channel.read_through,
            channel.unread_attention,
            channel.unread_attention_count
        ),
        (own.sequence, second.sequence, false, 0)
    );
}

#[test]
fn catalog_change_page_counts_each_channel_once_and_preserves_upsert_state() {
    let f = Fixture::new();
    let settings = || ChannelSettings {
        attention_questions: true,
        ..quiet()
    };
    let first = f.wide(settings());
    f.sql(&format!(
        "UPDATE channels SET name='first' WHERE id='{}'",
        first.as_ref()
    ));
    let second = f.create(
        &f.user,
        WORKSPACE,
        MembershipMode::WorkspaceWide,
        vec![],
        settings(),
    );
    let workspaces = || Ok([WORKSPACE.into()].into_iter().collect());
    let fetch = |read: CatalogRead<'_>| {
        f.engine
            .catalog_request(read, f.user.id.as_ref(), 64, 0, workspaces, || false)
            .unwrap()
    };
    let ChannelResponse::CatalogSnapshot { cursor, .. } = fetch(CatalogRead::Snapshot(None)) else {
        panic!("expected catalog baseline");
    };
    let question = |channel: &ChannelId, key: &str| {
        posted(
            f.as_actor(
                &f.a,
                send(
                    channel,
                    ChannelPost {
                        intent: PostIntent::Question,
                        ..post(key)
                    },
                ),
            )
            .unwrap(),
        )
    };
    question(&first, "first-q1");
    question(&second, "second-q1");
    let ordinary = posted(
        f.as_actor(&f.a, send(&first, post("first-ordinary")))
            .unwrap(),
    );
    let second_q2 = question(&second, "second-q2");
    let first_q2 = question(&first, "first-q2");

    let ChannelResponse::CatalogChanges {
        changes,
        cursor: next,
        more,
    } = fetch(CatalogRead::Changes(&cursor))
    else {
        panic!("expected catalog changes");
    };
    assert!(!more);
    assert_eq!(changes.len(), 5);
    let mut first_events = 0;
    let mut second_events = 0;
    for change in &changes {
        let ChannelCatalogChange::Upsert { channel } = change else {
            panic!("expected channel upsert");
        };
        if channel.id == first {
            first_events += 1;
            assert_eq!(
                (
                    channel.last_sequence,
                    channel.read_through,
                    channel.unread_attention,
                    channel.unread_attention_count
                ),
                (first_q2.sequence, 0, true, 2)
            );
        } else {
            assert_eq!(channel.id, second);
            second_events += 1;
            assert_eq!(
                (
                    channel.last_sequence,
                    channel.read_through,
                    channel.unread_attention,
                    channel.unread_attention_count
                ),
                (second_q2.sequence, 0, true, 2)
            );
        }
    }
    assert_eq!((first_events, second_events), (3, 2));

    f.request(mark(&first, ordinary.sequence)).unwrap();
    let ChannelResponse::CatalogChanges { changes, more, .. } = fetch(CatalogRead::Changes(&next))
    else {
        panic!("expected read position change");
    };
    assert!(!more);
    assert!(
        matches!(changes.as_slice(), [ChannelCatalogChange::Upsert { channel }]
            if channel.id == first
                && channel.last_sequence == first_q2.sequence
                && channel.read_through == ordinary.sequence
                && channel.unread_attention
                && channel.unread_attention_count == 1),
        "{changes:?}"
    );
}

#[test]
fn catalog_retirement_only_reconciles_topology_for_workspace_closure() {
    let f = Fixture::new();
    let fetch = |workspaces: &[&str]| {
        f.engine
            .catalog_request(
                CatalogRead::Snapshot(None),
                f.user.id.as_ref(),
                8,
                0,
                || {
                    Ok(workspaces
                        .iter()
                        .map(|workspace| (*workspace).into())
                        .collect())
                },
                || false,
            )
            .unwrap()
    };
    let baseline = fetch(&[WORKSPACE, OTHER_WORKSPACE]);
    f.engine.reconcile_retired_work();
    // The topology provider's empty set is ignored when only pending work was retired.
    assert_eq!(fetch(&[]), baseline);
    f.engine.retire_workspace();
    let ChannelResponse::CatalogSnapshot { channels, .. } = fetch(&[WORKSPACE]) else {
        panic!("expected fresh catalog after closure");
    };
    assert_eq!(channels.len(), 3);
    assert!(
        channels
            .iter()
            .all(|channel| channel.workspace_id == WORKSPACE)
    );
}

#[test]
fn catalog_subscription_returns_progress_past_filtered_changes() {
    let f = Fixture::new();
    let id = f.wide(quiet());
    let workspaces = || Ok([OTHER_WORKSPACE.into()].into_iter().collect());
    let ChannelResponse::CatalogSnapshot { cursor, .. } = f
        .engine
        .catalog_request(
            CatalogRead::Snapshot(None),
            f.user.id.as_ref(),
            8,
            0,
            workspaces,
            || false,
        )
        .unwrap()
    else {
        panic!("expected catalog baseline");
    };
    // This journal entry is in a workspace outside the live catalog.
    f.engine
        .with_store(|store| {
            store.connection.execute(
                "UPDATE channels SET workspace_wide=1-workspace_wide WHERE id=?1",
                [id.as_ref()],
            )?;
            Ok(())
        })
        .unwrap();
    thread::scope(|scope| {
        let (completed, result) = crossbeam_channel::bounded(1);
        let (fixture, cursor) = (&f, &cursor);
        scope.spawn(move || {
            let response = fixture.engine.catalog_request(
                CatalogRead::Changes(cursor),
                fixture.user.id.as_ref(),
                8,
                MAX_WAIT_MS,
                workspaces,
                || false,
            );
            let _ = completed.send(response);
        });
        assert_eq!(
            result
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap(),
            ChannelResponse::CatalogChanges {
                cursor: ChannelCatalogCursor {
                    store_id: cursor.store_id.clone(),
                    sequence: cursor.sequence + 1,
                },
                changes: vec![],
                more: false,
            }
        );
    });
}

#[test]
fn catalog_overrun_resets_without_losing_history_or_unread() {
    let f = Fixture::new();
    let id = f.wide(ChannelSettings {
        attention_questions: true,
        ..quiet()
    });
    let workspaces = || Ok([WORKSPACE.into()].into_iter().collect());
    let fetch = |read: CatalogRead<'_>| {
        f.engine
            .catalog_request(read, f.user.id.as_ref(), 1, 0, workspaces, || false)
            .unwrap()
    };
    let ChannelResponse::CatalogSnapshot {
        cursor,
        next_after: Some(after),
        ..
    } = fetch(CatalogRead::Snapshot(None))
    else {
        panic!("expected paged baseline");
    };
    f.as_actor(
        &f.a,
        send(
            &id,
            ChannelPost {
                intent: PostIntent::Question,
                ..post("still unread")
            },
        ),
    )
    .unwrap();
    // Exercise the real bounded journal without one fsync per synthetic settings update.
    f.engine
        .with_store(|store| {
            let tx = store.connection.transaction()?;
            {
                let mut update =
                    tx.prepare("UPDATE channels SET workspace_wide=1-workspace_wide WHERE id=?1")?;
                for _ in 0..4096 {
                    update.execute([id.as_ref()])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        fetch(CatalogRead::Changes(&cursor)),
        ChannelResponse::CatalogReset {}
    );
    assert_eq!(
        fetch(CatalogRead::Snapshot(Some(&after))),
        ChannelResponse::CatalogReset {}
    );
    let user_catalog = f
        .engine
        .catalog_request(
            CatalogRead::Snapshot(None),
            f.user.id.as_ref(),
            4,
            0,
            workspaces,
            || false,
        )
        .unwrap();
    let ChannelResponse::CatalogSnapshot {
        channels, cursor, ..
    } = user_catalog
    else {
        panic!("expected fresh catalog");
    };
    assert!(
        channels
            .iter()
            .any(|c| c.id == id && c.unread_attention && c.last_sequence == 1)
    );
    assert_eq!(
        fetch(CatalogRead::Changes(&cursor)),
        ChannelResponse::CatalogChanges {
            changes: vec![],
            cursor: cursor.clone(),
            more: false,
        }
    );
    let ChannelResponse::History { messages, .. } = f.request(messages(&id, None, 4)).unwrap()
    else {
        panic!("expected history");
    };
    assert_eq!(messages[0].text, post("still unread").text);
}

#[test]
fn pending_channel_attention_survives_migrating_pre_ordered_catalog() {
    let f = Fixture::new();
    let id = f.wide(ChannelSettings {
        attention_reports: true,
        ..quiet()
    });
    let post = posted(
        f.as_actor(
            &f.a,
            send(
                &id,
                ChannelPost {
                    intent: PostIntent::Report,
                    ..post("recoverable report")
                },
            ),
        )
        .unwrap(),
    );
    f.drop_ordered_wake_schema();
    f.sql(
        "DROP INDEX pending_channel_attention;
         ALTER TABLE notification_work DROP COLUMN attention_posted_ms;
         ALTER TABLE notification_work DROP COLUMN attention_origin;
         CREATE INDEX pending_channel_attention ON notification_work(message_id)
            WHERE pending=1 AND launch_id IS NULL;
         PRAGMA user_version=14;",
    );
    let Fixture { root, engine, .. } = f;
    drop(engine);
    let read_pending = || {
        let store = super::store::AttentionStore::open(root.path())
            .unwrap()
            .unwrap();
        let event = store.next().unwrap().unwrap();
        assert_eq!(event.channel_id, id);
        assert_eq!(event.message_id, post.id);
        assert_eq!(event.posted_at_ms, post.posted_at_ms);
        assert!(event.origin.is_none());
        store
    };
    read_pending();
    let reopened = ChannelEngine::new(root.path().to_owned());
    reopened.with_store(|_| Ok(())).unwrap();
    let store = read_pending();
    store.finish(&post.id, false).unwrap();
    assert!(store.next().unwrap().is_none());
}

#[test]
fn schema_twenty_upgrade_installs_attention_index_and_preserves_state() {
    let f = Fixture::new();
    let id = f.wide(ChannelSettings {
        attention_questions: true,
        ..quiet()
    });
    let first = posted(
        f.as_actor(
            &f.a,
            send(
                &id,
                ChannelPost {
                    intent: PostIntent::Question,
                    ..post("first question")
                },
            ),
        )
        .unwrap(),
    );
    let _ordinary = posted(f.as_actor(&f.a, send(&id, post("ordinary note"))).unwrap());
    let second = posted(
        f.as_actor(
            &f.a,
            send(
                &id,
                ChannelPost {
                    intent: PostIntent::Question,
                    ..post("second question")
                },
            ),
        )
        .unwrap(),
    );
    f.request(mark(&id, first.sequence)).unwrap();
    f.engine
        .with_store(|store| {
            store.connection.execute(
                "INSERT INTO post_reply_acks(message_id,acknowledged) VALUES(?1,1)",
                [second.id.as_ref()],
            )?;
            store.connection.execute_batch(
                "DROP INDEX attention_posts;
                 DROP TABLE post_attachment_spans;
                 ALTER TABLE notification_work DROP COLUMN attention_workspace_name;
                 ALTER TABLE notification_work DROP COLUMN attention_channel_name;
                 PRAGMA user_version=20;",
            )?;
            Ok(())
        })
        .unwrap();
    let reader = super::store::AttentionStore::open(f.root.path())
        .unwrap()
        .unwrap();
    let mut settled = 0;
    while let Some(event) = reader.next().unwrap() {
        assert!(event.message_id == first.id || event.message_id == second.id);
        assert!(event.workspace_name.is_none() && event.channel_name.is_none());
        reader
            .finish(&event.message_id, event.origin.is_some())
            .unwrap();
        settled += 1;
    }
    assert_eq!(settled, 2);
    let f = f.reopen();
    let (version, index) = f
        .engine
        .with_store(|store| {
            let version = store
                .connection
                .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?;
            let index = store.connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema
                               WHERE type='index' AND name='attention_posts')",
                [],
                |row| row.get::<_, bool>(0),
            )?;
            Ok((version, index))
        })
        .unwrap();
    assert_eq!((version, index), (25, true));
    assert_eq!(f.reply_ack_receipt_count(), 1);
    let snapshot_columns: i64 = f
        .engine
        .with_store(|store| {
            Ok(store.connection.query_row(
                "SELECT count(*) FROM pragma_table_info('notification_work')
                 WHERE name IN ('attention_workspace_name','attention_channel_name')",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(snapshot_columns, 2);
    let third = posted(
        f.engine
            .request(
                send(
                    &id,
                    ChannelPost {
                        intent: PostIntent::Question,
                        ..post("third question")
                    },
                ),
                |workspace| {
                    let mut authority = f.authority(&f.a, workspace)?;
                    authority.workspace_name = Some("Workspace Display".into());
                    Ok(authority)
                },
                |_| true,
                || false,
            )
            .unwrap(),
    );
    let labels: (Option<String>, Option<String>) = f
        .engine
        .with_store(|store| {
            Ok(store.connection.query_row(
                "SELECT attention_workspace_name,attention_channel_name
                 FROM notification_work WHERE message_id=?1 AND launch_id IS NULL",
                [third.id.as_ref()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(
        labels,
        (
            Some("Workspace Display".to_owned()),
            Some("ordinary".to_owned())
        )
    );
    let seen = reader.next().unwrap().unwrap();
    assert_eq!(seen.message_id, third.id);
    assert_eq!(seen.workspace_name.as_deref(), Some("Workspace Display"));
    assert_eq!(seen.channel_name.as_deref(), Some("ordinary"));
    assert_eq!(seen.author_name.as_deref(), Some("Coordinator"));
    let workspaces = || Ok([WORKSPACE.into()].into_iter().collect());
    let ChannelResponse::CatalogSnapshot { channels, .. } = f
        .engine
        .catalog_request(
            CatalogRead::Snapshot(None),
            f.user.id.as_ref(),
            8,
            0,
            workspaces,
            || false,
        )
        .unwrap()
    else {
        panic!("expected catalog snapshot");
    };
    let channel = channels.iter().find(|channel| channel.id == id).unwrap();
    assert_eq!(
        (
            channel.last_sequence,
            channel.read_through,
            channel.unread_attention,
            channel.unread_attention_count
        ),
        (third.sequence, first.sequence, true, 2)
    );
}

#[test]
fn attention_survives_last_workspace_closure_and_waits_for_host_ack() {
    use crate::notifications::NotificationService;
    use crate::registry::notification_capture::ChannelAttentionWorker;
    use bkpr_protocol::{ChannelAttentionKind, ChannelNotificationSource, SessionInfo};
    use std::time::Instant;

    let mut f = Fixture::new();
    let origin = SessionInfo {
        name: format!("x{}", "é".repeat(600)),
        session_id: "origin-session".into(),
        daemon_id: "origin-daemon".into(),
        session_instance_id: "origin-instance".into(),
    };
    let sessions = f.root.path().join("sessions");
    let session_root = sessions.join(bkpr_protocol::session_key(&origin.name).unwrap());
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&session_root)
        .unwrap();
    f.engine = ChannelEngine::for_session(session_root.clone(), &origin);
    let channel = f.wide(ChannelSettings {
        attention_reports: true,
        agent_wake: WakePolicy::All,
        ..quiet()
    });
    let committed = posted(
        f.engine
            .request(
                send(
                    &channel,
                    ChannelPost {
                        intent: PostIntent::Report,
                        ..post("accepted-before-workspace-closure")
                    },
                ),
                |workspace| f.authority(&f.a, workspace),
                |_| false, // Closed after authority admitted the post.
                || false,
            )
            .unwrap(),
    );
    let work = f.work(&committed.id);
    assert!(
        work.iter()
            .any(|(_, launch, _, pending)| launch.is_none() && *pending)
    );
    assert!(
        work.iter()
            .any(|(_, launch, _, pending)| launch.is_some() && !*pending)
    );
    let Fixture { root, engine, .. } = f;
    drop(engine);

    let notifications = root.path().join("notifications");
    let host = NotificationService::open(&notifications).unwrap();
    host.shutdown().unwrap();
    assert!(
        super::deliver_channel_attention(
            &session_root,
            &host,
            || panic!("origin must be persisted"),
            &mut 0,
            &|| false,
        )
        .unwrap()
        .is_some()
    );
    let outbox = super::store::AttentionStore::open(&session_root)
        .unwrap()
        .unwrap();
    let failed = outbox.next().unwrap().unwrap();
    assert_eq!(failed.message_id, committed.id);
    let source = ChannelNotificationSource {
        session: failed.origin.unwrap(),
        workspace_id: failed.workspace_id,
        channel_id: failed.channel_id,
        message_id: committed.id,
        sequence: committed.sequence,
        intent: ChannelAttentionKind::Report,
    };
    assert_eq!(source.session.session_id, origin.session_id);
    assert_eq!(source.session.daemon_id, origin.daemon_id);
    assert_eq!(
        source.session.session_instance_id,
        origin.session_instance_id
    );
    assert_eq!(source.session.name, origin.name[..1023]);

    let host = NotificationService::open(&notifications).unwrap();
    // Simulate host commit followed by loss of the ACK before clearing the outbox.
    host.record_channel_attention_with_content(
        source.clone(),
        crate::notifications::NotificationContent::default(),
        committed.posted_at_ms,
        &|| true,
    )
    .unwrap();
    assert!(outbox.next().unwrap().is_some());
    let worker = ChannelAttentionWorker::host(sessions, host.clone()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while outbox.next().unwrap().is_some() {
        assert!(
            Instant::now() < deadline,
            "closed session's outbox did not drain"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        channel_notifications(&host),
        [(source, committed.posted_at_ms)]
    );
    worker.stop();
    host.shutdown().unwrap();
}

#[test]
fn blocked_host_rechecks_at_the_oldest_post_expiry() {
    use super::store::{AttentionStore, unix_time_ms};
    use crate::notifications::{CHANNEL_ATTENTION_RETRY_MS, NotificationService};

    let f = Fixture::new();
    let channel = f.wide(ChannelSettings {
        attention_reports: true,
        ..quiet()
    });
    let send_report = |key| {
        posted(
            f.as_actor(
                &f.a,
                send(
                    &channel,
                    ChannelPost {
                        intent: PostIntent::Report,
                        ..post(key)
                    },
                ),
            )
            .unwrap(),
        )
        .id
    };
    let mut ids = [send_report("one"), send_report("two")];
    ids.sort_unstable_by(|a, b| a.as_ref().cmp(b.as_ref()));
    let [younger, older] = ids;
    let now = unix_time_ms().unwrap();
    set_attention_time(&f, &younger, now);
    let nearly_expired = now - CHANNEL_ATTENTION_RETRY_MS + 60_000;
    set_attention_time(&f, &older, nearly_expired);

    let service = NotificationService::open(&f.root.path().join("notifications")).unwrap();
    let next_due = || {
        let mut host_retry_at = u64::MAX;
        super::deliver_channel_attention(
            f.root.path(),
            &service,
            || panic!("a blocked host must not try to deliver"),
            &mut host_retry_at,
            &|| false,
        )
        .unwrap()
    };
    assert_eq!(
        next_due(),
        Some(nearly_expired + CHANNEL_ATTENTION_RETRY_MS)
    );
    set_attention_time(&f, &older, now - CHANNEL_ATTENTION_RETRY_MS);
    assert_eq!(next_due(), Some(now + CHANNEL_ATTENTION_RETRY_MS));
    let outbox = AttentionStore::open(f.root.path()).unwrap().unwrap();
    assert_eq!(outbox.next().unwrap().unwrap().message_id, younger);
    service.shutdown().unwrap();
}

fn deliver_attention(f: &Fixture, service: &crate::notifications::NotificationService) {
    let next = super::deliver_channel_attention(
        f.root.path(),
        service,
        || {
            Ok(bkpr_protocol::SessionInfo {
                name: "session".into(),
                session_id: "session".into(),
                daemon_id: "daemon".into(),
                session_instance_id: "instance".into(),
            })
        },
        &mut 0,
        &|| false,
    )
    .unwrap();
    assert_eq!(next, None, "every pending event must be settled");
}

/// Source and observation time of each retained channel notification.
fn channel_notifications(
    service: &crate::notifications::NotificationService,
) -> Vec<(bkpr_protocol::ChannelNotificationSource, u64)> {
    use bkpr_protocol::{
        NotificationPage, NotificationQuery, NotificationRequest, NotificationSource,
    };

    let page = service
        .request(
            NotificationRequest::Inspect {
                query: NotificationQuery {
                    include_channel_attention: true,
                    supports_channel_notes: true,
                    ..Default::default()
                },
                after: None,
            },
            None,
            &|| true,
        )
        .unwrap()
        .into_json()
        .unwrap();
    serde_json::from_value::<NotificationPage>(page)
        .unwrap()
        .notifications
        .into_iter()
        .map(|record| match record.source {
            NotificationSource::Channel(source) => (source, record.observed_at_ms),
            source => panic!("unexpected source: {source:?}"),
        })
        .collect()
}

fn set_attention_time(f: &Fixture, message: &MessageId, posted_at_ms: u64) {
    f.sql(&format!(
        "UPDATE posts SET summary=json_set(summary,'$.posted_at_ms',{posted_at_ms}) WHERE id='{0}';
         UPDATE notification_work SET attention_posted_ms={posted_at_ms} WHERE message_id='{0}';",
        message.as_ref()
    ));
}

fn age_attention(f: &Fixture, message: &MessageSummary, age_ms: u64) -> u64 {
    let posted_at_ms = message.posted_at_ms - age_ms;
    set_attention_time(f, &message.id, posted_at_ms);
    posted_at_ms
}

#[test]
fn pending_notes_reach_the_host_once_and_do_not_block_later_attention() {
    use crate::notifications::{CHANNEL_ATTENTION_RETRY_MS, NotificationService};
    use bkpr_protocol::ChannelAttentionKind;

    let f = Fixture::new();
    let channel = f.wide(ChannelSettings {
        attention_notes: true,
        attention_questions: true,
        attention_reports: true,
        ..quiet()
    });
    let send_as_agent = |key: &str, intent| {
        let body = ChannelPost {
            intent,
            ..post(key)
        };
        posted(f.as_actor(&f.a, send(&channel, body)).unwrap())
    };
    let expired = send_as_agent("expired", PostIntent::Note);
    let stuck = send_as_agent("stuck", PostIntent::Note);
    let question = send_as_agent("question", PostIntent::Question);
    let report = send_as_agent("report", PostIntent::Report);
    age_attention(&f, &expired, CHANNEL_ATTENTION_RETRY_MS);
    let stuck_at = age_attention(&f, &stuck, 24 * 60 * 60 * 1000);
    let question_at = age_attention(&f, &question, 2_000);
    let report_at = age_attention(&f, &report, 1_000);

    let service = NotificationService::open(&f.root.path().join("notifications")).unwrap();
    deliver_attention(&f, &service);
    let expected = [
        (stuck.id.clone(), ChannelAttentionKind::Note, stuck_at),
        (question.id, ChannelAttentionKind::Question, question_at),
        (report.id, ChannelAttentionKind::Report, report_at),
    ];
    let delivered = || {
        channel_notifications(&service)
            .into_iter()
            .map(|(source, observed_at_ms)| (source.message_id, source.intent, observed_at_ms))
            .collect::<Vec<_>>()
    };
    assert_eq!(delivered(), expected);

    // The host accepted the note, but the session lost that acknowledgement.
    f.sql(&format!(
        "UPDATE notification_work SET pending=1 WHERE message_id='{}' AND launch_id IS NULL;",
        stuck.id.as_ref()
    ));
    deliver_attention(&f, &service);
    assert_eq!(delivered(), expected);
    service.shutdown().unwrap();
}

#[test]
fn only_an_agent_note_addressed_to_the_user_overrides_quiet_channel_attention() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let user_post = posted(f.request(send(&channel, post("user"))).unwrap());
    let agent_post = posted(f.as_actor(&f.b, send(&channel, post("agent"))).unwrap());
    let attention = |actor: &Participant, body: ChannelPost| {
        let request = send(&channel, body);
        let receipt = f.as_actor(actor, request.clone()).unwrap();
        assert_eq!(f.as_actor(actor, request).unwrap(), receipt);
        let ChannelResponse::Posted {
            message, attention, ..
        } = receipt
        else {
            panic!("post reply")
        };
        let queued = f
            .work(&message.id)
            .iter()
            .filter(|(_, launch, ..)| launch.is_none())
            .count();
        assert_eq!(queued, usize::from(attention));
        attention
    };
    let mention = |key: &str, target: &Participant| ChannelPost {
        mentions: vec![target.id.clone()],
        ..post(key)
    };
    let reply = |key: &str, target: &MessageSummary| ChannelPost {
        reply_to: Some(target.id.clone()),
        ..post(key)
    };

    assert!(attention(&f.a, mention("mention-user", &f.user)));
    assert!(attention(&f.a, reply("reply-to-user", &user_post)));

    // Questions and reports keep following the channel's own settings.
    for intent in [PostIntent::Question, PostIntent::Report] {
        let body = ChannelPost {
            intent,
            ..mention(&format!("{intent:?}"), &f.user)
        };
        assert!(!attention(&f.a, body));
    }
    assert!(!attention(&f.a, mention("mention-agent", &f.b)));
    assert!(!attention(&f.a, reply("reply-to-agent", &agent_post)));
    assert!(!attention(
        &f.a,
        ChannelPost {
            text: "@User please look".into(),
            ..post("plain-text")
        }
    ));
    assert!(!attention(&f.user, mention("own-mention", &f.user)));
    assert!(!attention(&f.user, reply("own-reply", &user_post)));
}

#[test]
fn agent_direct_messages_notify_the_user_only_when_they_mention_the_user() {
    let f = Fixture::new();
    let attention = |key: &str, mentions: Vec<ParticipantId>| {
        let body = ChannelPost {
            mentions,
            ..post(key)
        };
        let (response, _) = f
            .engine
            .with_store(|store| {
                store.post_direct(
                    body,
                    f.authority(&f.b, WORKSPACE)?,
                    "launch-a",
                    WORKSPACE,
                    super::ChannelRoutes {
                        workspace: Some(WORKSPACE),
                        exact_mentions: Some(("launch-b", 1)),
                        publish: &|_| {},
                        binding_live: &|_, _| true,
                        direct_peer: &|_| Ok(None),
                        fence_user_mentions: &|_, _| unreachable!("agent direct post"),
                    },
                    None,
                    || {
                        Ok(WorkspaceParticipant {
                            actor: f.a.clone(),
                            launch_id: Some("launch-a".into()),
                            binding_revision: 1,
                            model: None,
                        })
                    },
                )
            })
            .unwrap();
        let ChannelResponse::Posted { attention, .. } = response else {
            panic!("direct post receipt")
        };
        attention
    };
    assert!(!attention("plain", Vec::new()));
    assert!(!attention(
        "peer",
        vec![ParticipantId(super::agent_mention_id("launch-a", 1))]
    ));
    assert!(attention("user", vec![f.user.id.clone()]));
}

#[test]
fn channel_attention_event_carries_message_content_and_labels_without_attachments() {
    let f = Fixture::new();
    let channel = f.wide(ChannelSettings {
        attention_questions: true,
        ..quiet()
    });
    let attachment = uploaded(f.as_actor(&f.a, upload(&channel, png())).unwrap());
    let mut body = post("attention-content");
    body.intent = PostIntent::Question;
    body.text = "Please review [Image 1]".into();
    body.attachments.push(attachment.id.clone());
    body.attachment_spans.push(ChannelAttachmentSpan {
        start: 14,
        end: 23,
        attachment_id: attachment.id,
    });
    let committed = posted(
        f.engine
            .request(
                send(&channel, body),
                |workspace| {
                    let mut authority = f.authority(&f.a, workspace)?;
                    authority.workspace_name = Some("Workspace Display".into());
                    Ok(authority)
                },
                |_| true,
                || false,
            )
            .unwrap(),
    );
    let outbox = super::store::AttentionStore::open(f.root.path())
        .unwrap()
        .unwrap();
    let event = outbox.next().unwrap().unwrap();
    assert_eq!(event.message_id, committed.id);
    assert_eq!(event.body.as_deref(), Some("Please review [Image 1]"));
    assert!(!event.body.as_deref().unwrap().contains("Example"));
    assert_eq!(event.author_name.as_deref(), Some("Coordinator"));
    assert_eq!(event.channel_name.as_deref(), Some("ordinary"));
    assert_eq!(event.workspace_name.as_deref(), Some("Workspace Display"));
    outbox.finish(&committed.id, false).unwrap();
    let cleared: (Option<String>, Option<String>) = f
        .engine
        .with_store(|store| {
            Ok(store.connection.query_row(
                "SELECT attention_workspace_name,attention_channel_name
                 FROM notification_work WHERE message_id=?1 AND launch_id IS NULL",
                [committed.id.as_ref()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(cleared, (None, None));
}

#[test]
fn admission_refusals_preserve_message_and_typed_fact() {
    let active = std::sync::atomic::AtomicUsize::new(16);
    let capacity = match super::Permit::acquire(&active, 16) {
        Ok(_) => panic!("permit unexpectedly acquired"),
        Err(error) => error,
    };
    assert_eq!(capacity.to_string(), "channel request capacity exceeded");
    assert!(matches!(
        capacity.downcast_ref::<super::ChannelAdmission>(),
        Some(super::ChannelAdmission::Capacity)
    ));
    let store = super::StoreAdmission::Busy.into_error();
    assert_eq!(store.to_string(), "channel store busy");
    assert!(store.downcast_ref::<super::ChannelAdmission>().is_none());
    let store = super::StoreAdmission::Busy.into_admission_error();
    assert_eq!(store.to_string(), "channel store busy");
    assert!(matches!(
        store.downcast_ref::<super::ChannelAdmission>(),
        Some(super::ChannelAdmission::StoreBusy)
    ));
}

#[test]
fn admission_gate_deadline_and_cancellation_preserve_typed_facts() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::Instant;

    let gate = super::AdmissionGate::new(1);
    let held = gate
        .acquire(Instant::now() + Duration::from_secs(1), &|| false)
        .unwrap();
    let started = Instant::now();
    let error = match gate.acquire(started + Duration::from_millis(30), &|| false) {
        Ok(_) => panic!("saturated admission unexpectedly acquired"),
        Err(error) => error,
    };
    assert!(started.elapsed() >= Duration::from_millis(25));
    assert_eq!(error.to_string(), "channel request capacity exceeded");
    assert!(matches!(
        error.downcast_ref::<super::ChannelAdmission>(),
        Some(super::ChannelAdmission::Capacity)
    ));
    assert_eq!(gate.waiting(), 0);
    drop(held);

    let held = gate
        .acquire(Instant::now() + Duration::from_secs(1), &|| false)
        .unwrap();
    let cancelled = Arc::new(AtomicBool::new(false));
    thread::scope(|scope| {
        let gate_ref = &gate;
        let flag = Arc::clone(&cancelled);
        let waiter = scope.spawn(move || {
            gate_ref.acquire(Instant::now() + Duration::from_secs(2), &|| {
                flag.load(Ordering::Acquire)
            })
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        while gate.waiting() < 1 {
            assert!(Instant::now() < deadline, "cancelled waiter did not queue");
            thread::sleep(Duration::from_millis(1));
        }
        cancelled.store(true, Ordering::Release);
        let error = match waiter.join().unwrap() {
            Ok(_) => panic!("cancelled waiter acquired a permit"),
            Err(error) => error,
        };
        assert_eq!(error.to_string(), "channel request cancelled");
        assert!(error.downcast_ref::<super::ChannelAdmission>().is_none());
    });
    assert_eq!(gate.waiting(), 0);
    drop(held);
}

#[test]
fn admission_gate_wait_is_fifo() {
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Instant;

    let gate = super::AdmissionGate::new(1);
    let held = gate
        .acquire(Instant::now() + Duration::from_secs(1), &|| false)
        .unwrap();
    let order = Arc::new(Mutex::new(Vec::new()));
    let (first_ready, first_ready_rx) = mpsc::sync_channel(1);
    let (first_release, first_release_rx) = mpsc::sync_channel(1);
    let (second_ready, second_ready_rx) = mpsc::sync_channel(1);
    thread::scope(|scope| {
        let gate_ref = &gate;
        let first_order = Arc::clone(&order);
        let first = scope.spawn(move || {
            let permit = gate_ref
                .acquire(Instant::now() + Duration::from_secs(2), &|| false)
                .unwrap();
            first_order.lock().unwrap().push(1);
            first_ready.send(()).unwrap();
            let _ = first_release_rx.recv_timeout(Duration::from_secs(1));
            drop(permit);
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        while gate.waiting() < 1 {
            assert!(Instant::now() < deadline, "first waiter did not queue");
            thread::sleep(Duration::from_millis(1));
        }
        let gate_ref = &gate;
        let second_order = Arc::clone(&order);
        let second = scope.spawn(move || {
            let _permit = gate_ref
                .acquire(Instant::now() + Duration::from_secs(2), &|| false)
                .unwrap();
            second_order.lock().unwrap().push(2);
            second_ready.send(()).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        while gate.waiting() < 2 {
            assert!(Instant::now() < deadline, "second waiter did not queue");
            thread::sleep(Duration::from_millis(1));
        }
        drop(held);
        first_ready_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(second_ready_rx.try_recv().is_err());
        first_release.send(()).unwrap();
        second_ready_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        first.join().unwrap();
        second.join().unwrap();
    });
    assert_eq!(*order.lock().unwrap(), vec![1, 2]);
    assert_eq!(gate.waiting(), 0);
}

#[test]
fn store_admission_deadline_preserves_typed_busy() {
    use std::time::Instant;

    let f = Fixture::new();
    let writer = match f
        .engine
        .acquire_store(Instant::now() + Duration::from_secs(1), &|| false)
    {
        Ok(writer) => writer,
        Err(_) => panic!("free store was unexpectedly unavailable"),
    };
    let started = Instant::now();
    let error = match f.engine.with_available_store_admission(
        started + Duration::from_millis(30),
        &|| false,
        |_| Ok(()),
    ) {
        Ok(()) => panic!("occupied store was unexpectedly acquired"),
        Err(error) => error,
    };
    assert!(started.elapsed() >= Duration::from_millis(25));
    assert_eq!(error.to_string(), "channel store busy");
    assert!(matches!(
        error.downcast_ref::<super::ChannelAdmission>(),
        Some(super::ChannelAdmission::StoreBusy)
    ));
    drop(writer);
}
