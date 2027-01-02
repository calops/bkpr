use super::*;
use bkpr_protocol::roles::{
    RoleAttribution, RoleGrant, RoleGrantId, RoleOrigin, RoleThread, WorkspaceRole,
};
use serde_json::json;
use std::{
    collections::BTreeSet,
    sync::{Arc, atomic::AtomicUsize},
};

pub(super) fn grant(actor: &Participant, launch: &str, tenure: &str) -> RoleGrant {
    RoleGrant {
        id: RoleGrantId(tenure.into()),
        workspace_id: WORKSPACE.into(),
        role: WorkspaceRole::Coordinator,
        holder: ChannelMentionBinding {
            participant_id: actor.id.clone(),
            launch_id: launch.into(),
            binding_generation: 1,
        },
        display_name: actor.display_name.clone(),
        origin: RoleOrigin::Command,
        granted_at_ms: 1,
        channel_id: ChannelId(format!("channel-{tenure}")),
    }
}

pub(super) fn install(f: &Fixture, grant: &RoleGrant) -> Result<Option<RoleGrant>> {
    f.engine
        .with_delivery_store(&|| false, &|_| true, |store| store.set_role(grant.clone()))
}

fn fetch(channel_id: &ChannelId, message: &MessageSummary) -> ChannelRequest {
    ChannelRequest::Read {
        supports_attachment_spans: false,
        supports_events: false,
        supports_questions: false,
        supports_file_attachments: true,
        channel_id: channel_id.clone(),
        message_id: message.id.clone(),
    }
}

fn roster(f: &Fixture, channel: &ChannelId) -> Vec<ChannelRosterEntry> {
    let ChannelResponse::UserRoster {
        participants,
        next_after: None,
    } = f
        .request(ChannelRequest::UserRoster {
            workspace_id: WORKSPACE.into(),
            channel_id: Some(channel.clone()),
            after: None,
            limit: 10,
        })
        .unwrap()
    else {
        panic!("user roster reply");
    };
    participants
}

fn claim_for(
    f: &Fixture,
    recipient: &Participant,
    claim: &ChannelClaim<'_>,
) -> Option<ChannelWake> {
    f.engine
        .with_store(|store| {
            store.claim_wakes(
                claim,
                Some(WORKSPACE),
                &|workspace| f.authority(recipient, workspace),
                || Ok(()),
            )
        })
        .unwrap()
}

#[test]
fn occupied_coordinator_route_does_not_collect_workspace_roster() {
    use super::super::{ChannelRoutes, RosterScope};

    let f = Fixture::new();
    let channel = f.wide(ChannelSettings {
        user_wake: WakePolicy::CoordinatorFirst,
        ..ChannelSettings::default()
    });
    install(&f, &grant(&f.a, "launch-a", "one")).unwrap();
    let admissions = Cell::new(0);
    let fence = std::sync::Mutex::new(());
    let (receipt, _) = f
        .engine
        .request_routed(
            send(&channel, post("unaddressed note")),
            |workspace, scope| {
                let admission = admissions.get();
                admissions.set(admission + 1);
                let mut authority = f.authority(&f.user, workspace)?;
                match (admission, scope) {
                    (0, RosterScope::WithoutAgents) => {
                        authority
                            .participants
                            .retain(|entry| entry.launch_id.is_none());
                    }
                    (1, RosterScope::Tenure("launch-a")) => {
                        authority.participants.retain(|entry| {
                            entry.launch_id.as_deref().is_none_or(|id| id == "launch-a")
                        })
                    }
                    _ => panic!("occupied route must only ask for the caller and exact holder"),
                }
                Ok(authority)
            },
            |_| true,
            || false,
            ChannelRoutes {
                workspace: None,
                exact_mentions: None,
                publish: &|_| {},
                binding_live: &|_, _| true,
                direct_peer: &|_| Ok(None),
                fence_user_mentions: &|_, _| Ok(fence.lock().unwrap()),
            },
        )
        .unwrap();
    assert_eq!(admissions.get(), 2);
    assert!(matches!(
        receipt,
        ChannelResponse::Posted { message, wake_count: 1, .. }
            if message.mentions == [f.a.id.clone()]
    ));
}

#[test]
fn each_private_tenure_follows_its_exact_launch_and_then_is_user_only() {
    let f = Fixture::new();
    f.engine
        .set_launch_liveness(|id| matches!(id, "launch-a" | "launch-b"));
    for actor in [&f.user, &f.a] {
        for name in ["#coordinator", "Coordinator", "  #COORDINATOR  "] {
            let denied = f.as_actor(
                actor,
                ChannelRequest::Create {
                    workspace_id: WORKSPACE.into(),
                    name: name.into(),
                    membership: MembershipMode::WorkspaceWide,
                    members: Vec::new(),
                    settings: quiet(),
                },
            );
            assert!(denied.unwrap_err().to_string().contains("reserved"));
        }
    }

    let a = grant(&f.a, "launch-a", "first");
    let b = grant(&f.b, "launch-b", "second");
    let old = &a.channel_id;
    assert_eq!(install(&f, &a).unwrap(), None);
    let role = f
        .list(&f.a)
        .into_iter()
        .find(|channel| channel.id == *old)
        .unwrap();
    assert_eq!(role.name, "#coordinator");
    assert_eq!(
        role.role_thread,
        Some(RoleThread {
            role: a.role,
            archived: false
        })
    );
    assert!(f.list(&f.b).iter().all(|channel| channel.id != *old));
    assert!(
        f.as_actor(&f.b, messages(old, None, 1))
            .unwrap_err()
            .is::<ChannelAccessLost>()
    );
    assert!(
        f.request(ChannelRequest::SetMembership {
            channel_id: old.clone(),
            membership: MembershipMode::WorkspaceWide,
            members: Vec::new(),
        })
        .is_err()
    );
    assert!(
        f.engine
            .with_store(|store| Ok(store.connection.query_row(
                "SELECT count(*) FROM members WHERE channel_id=?1",
                [old.as_ref()],
                |r| r.get::<_, u64>(0),
            )?))
            .unwrap()
            == 0
    );

    let entries = roster(&f, old);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].participant.id, f.a.id);
    assert_eq!(
        entries[0].role,
        Some(RoleAttribution {
            role: a.role,
            grant_id: a.id.clone()
        })
    );
    assert_eq!(entries[1].participant.id, f.user.id);
    let read_with_launch = |launch: &str, actor: &Participant, request| {
        f.engine.request(
            request,
            |workspace| {
                let mut authority = f.authority(actor, workspace)?;
                authority.launch_id = Some(launch.into());
                Ok(authority)
            },
            |_| true,
            || false,
        )
    };
    assert!(
        read_with_launch("recycled-launch", &f.a, messages(old, None, 1))
            .unwrap_err()
            .is::<ChannelAccessLost>()
    );
    let rebound = Participant {
        id: ParticipantId("rebound-a".into()),
        ..f.a.clone()
    };
    let written =
        posted(read_with_launch("launch-a", &rebound, send(old, post("rebound"))).unwrap());
    assert_eq!(
        written.role.as_ref().map(|role| &role.grant_id),
        Some(&a.id)
    );

    let mut user_post = post("private-user");
    user_post.mentions.push(f.a.id.clone());
    let delivered = posted(
        f.request(send_user(old, user_post, vec![a.holder.clone()]))
            .unwrap(),
    );
    assert!(delivered.role.is_none());
    let claim = f.wake_claim("private-role-wake", 1);
    assert_eq!(claim_for(&f, &f.a, &claim).unwrap().channel_id, *old);
    assert!(f.wake_lookup(&claim, Some(64)).is_ok());
    assert!(f.settle(&claim, "accepted", None, || Ok(())).unwrap());
    let settled = f.wake_record(claim.batch_id);
    f.request(send_user(old, post("unsettled-wake"), Vec::new()))
        .unwrap();
    let unresolved = f.wake_claim("unsettled-role-wake", 2);
    assert_eq!(claim_for(&f, &f.a, &unresolved).unwrap().channel_id, *old);
    let queued = posted(
        f.request(send_user(old, post("queued-wake"), Vec::new()))
            .unwrap(),
    );
    assert!(f.work(&queued.id)[0].3);

    assert_eq!(install(&f, &b).unwrap(), Some(a.clone()));
    assert_eq!(f.wake_record(claim.batch_id), settled);
    assert_eq!(f.wake_record(unresolved.batch_id), (true, None, None));
    assert!(!f.work(&queued.id)[0].3);
    assert!(
        f.wake_lookup(&claim, Some(64))
            .unwrap_err()
            .is::<ChannelAccessLost>()
    );
    for agent in [&f.a, &f.b] {
        assert!(
            f.as_actor(agent, fetch(old, &written))
                .unwrap_err()
                .is::<ChannelAccessLost>()
        );
        assert!(f.list(agent).iter().all(|channel| channel.id != *old));
    }
    let archived = f
        .list(&f.user)
        .into_iter()
        .find(|channel| channel.id == *old)
        .unwrap();
    assert!(archived.role_thread.unwrap().archived);
    let ChannelResponse::Message { message } = f.request(fetch(old, &written)).unwrap() else {
        panic!("archived exact read");
    };
    assert_eq!(message.message, written);
    assert_eq!(message.current_delegation, None);
    assert!(
        f.request(send_user(old, post("archived-compose"), Vec::new()))
            .is_err()
    );
    let entries = roster(&f, old);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].participant.id, f.user.id);
    assert!(
        f.as_actor(&f.b, send(&b.channel_id, post("second-tenure")))
            .is_ok()
    );
}

#[test]
fn role_attribution_outlives_delegation_without_widening_wake_source_access() {
    let f = Fixture::new();
    let a_live = Arc::new(AtomicBool::new(true));
    let liveness = a_live.clone();
    f.engine
        .set_launch_liveness(move |id| id == "launch-a" && liveness.load(Ordering::Relaxed));
    let relay = f.wide(ChannelSettings {
        agent_wake: WakePolicy::AddressedOnly,
        ..quiet()
    });
    let a = grant(&f.a, "launch-a", "live-grant");
    let before = posted(
        f.as_actor(&f.a, send(&relay, post("before-grant")))
            .unwrap(),
    );
    assert!(before.role.is_none());
    install(&f, &a).unwrap();
    let private = posted(
        f.as_actor(&f.a, send(&a.channel_id, post("private-source")))
            .unwrap(),
    );
    let relayed = |text: &str, source_channel: &ChannelId, source: &MessageSummary| {
        posted(
            f.as_actor(
                &f.a,
                send(
                    &relay,
                    ChannelPost {
                        mentions: vec![f.b.id.clone()],
                        source: Some(Box::new(ChannelSource {
                            channel_id: source_channel.clone(),
                            message_id: source.id.clone(),
                        })),
                        ..post(text)
                    },
                ),
            )
            .unwrap(),
        )
    };
    let public = relayed("first relay", &a.channel_id, &private);
    let claim = |batch_id, generation| ChannelClaim {
        recipient: ChannelRecipient {
            launch: "launch-b",
            binding: 1,
            participant: f.b.id.as_ref(),
        },
        batch_id,
        receiver_id: "recipient-b",
        generation,
        deadline: u64::MAX / 2,
    };
    let lookup = |claim: &ChannelClaim<'_>, source: bool| {
        f.engine
            .with_store(|store| {
                store.channel_wake_lookup(
                    claim.recipient,
                    claim.batch_id.to_owned(),
                    Some(1024),
                    Some(WORKSPACE),
                    source.then_some(WORKSPACE),
                    ChannelWakeAccess {
                        admit: &|workspace| f.authority(&f.b, workspace),
                        author_mention: &|_, _| Ok(None),
                        connected: &|| true,
                    },
                )
            })
            .unwrap()
    };
    let first = claim("first", 1);
    claim_for(&f, &f.b, &first).unwrap();
    let expanded = lookup(&first, true);
    assert_eq!(expanded["post"]["message"]["role"]["grant_id"], json!(a.id));
    assert_eq!(expanded["post"]["current_delegation"], json!(a.id));
    assert!(expanded["post"].get("source").is_none());

    let second_post = relayed("second relay", &relay, &public);
    let second = claim("second", 2);
    claim_for(&f, &f.b, &second).unwrap();
    assert!(lookup(&second, false)["post"].get("source").is_none());
    let with_source = lookup(&second, true);
    assert_eq!(
        with_source["post"]["source"]["current_delegation"],
        json!(a.id)
    );
    assert_eq!(
        with_source["post"]["source"]["message"]["id"],
        json!(public.id)
    );
    assert!(
        with_source["post"]["source"]["message"]
            .get("source")
            .is_none()
    );

    let exact = |workspace| {
        f.engine
            .with_store(|store| {
                store.compact_message(
                    fetch(&relay, &second_post),
                    &|id| f.authority(&f.b, id),
                    0,
                    1024,
                    Some(workspace),
                )
            })
            .unwrap()
    };
    assert_eq!(exact(WORKSPACE)["current_delegation"], json!(a.id));
    assert!(exact(OTHER_WORKSPACE).get("current_delegation").is_none());
    let ChannelResponse::Message { message } =
        f.as_actor(&f.b, fetch(&relay, &second_post)).unwrap()
    else {
        panic!("typed exact read");
    };
    assert_eq!(message.current_delegation, Some(a.id.clone()));

    a_live.store(false, Ordering::Relaxed);
    assert!(exact(WORKSPACE).get("current_delegation").is_none());
    let retired_batch = lookup(&second, true);
    assert!(retired_batch["post"].get("current_delegation").is_none());
    assert!(
        retired_batch["post"]["source"]
            .get("current_delegation")
            .is_none()
    );
    assert_eq!(
        retired_batch["post"]["message"]["role"]["grant_id"],
        json!(a.id)
    );
    f.engine
        .with_store(|store| {
            assert_eq!(store.remove_role(WORKSPACE), Some(a.clone()));
            Ok(())
        })
        .unwrap();
    a_live.store(true, Ordering::Relaxed);
    let next = grant(&f.a, "launch-a", "new-grant");
    assert_eq!(install(&f, &next).unwrap(), None);
    assert!(exact(WORKSPACE).get("current_delegation").is_none());
    let fresh = posted(f.as_actor(&f.a, send(&relay, post("next-tenure"))).unwrap());
    assert_eq!(fresh.role.unwrap().grant_id, next.id);
}

#[test]
fn archive_catalog_survives_recovery_and_failed_preparation_cannot_replace_a_grant() {
    let f = Fixture::new();
    let live_probes = Arc::new(AtomicUsize::new(0));
    let probes = live_probes.clone();
    f.engine.set_launch_liveness(move |_| {
        probes.fetch_add(1, Ordering::Relaxed);
        true
    });
    let a = grant(&f.a, "launch-a", "original");
    let b = grant(&f.b, "launch-b", "replacement");
    let catalog = |f: &Fixture, read| {
        f.engine.catalog_request(
            read,
            f.user.id.as_ref(),
            20,
            0,
            || Ok([WORKSPACE.to_owned()].into()),
            || false,
        )
    };
    let changes = |f: &Fixture, since| match catalog(f, CatalogRead::Changes(since)).unwrap() {
        ChannelResponse::CatalogChanges {
            cursor,
            changes,
            more: false,
        } => (cursor, changes),
        _ => panic!("catalog changes"),
    };
    let ChannelResponse::CatalogSnapshot { cursor, .. } =
        catalog(&f, CatalogRead::Snapshot(None)).unwrap()
    else {
        panic!("catalog snapshot");
    };
    install(&f, &a).unwrap();
    let (cursor, created) = changes(&f, &cursor);
    assert!(
        matches!(created.as_slice(), [ChannelCatalogChange::Upsert { channel }]
        if channel.id == a.channel_id && !channel.role_thread.unwrap().archived)
    );
    catalog(&f, CatalogRead::Snapshot(None)).unwrap();
    assert_eq!(live_probes.load(Ordering::Relaxed), 0);

    f.sql("CREATE TRIGGER fail_prepare BEFORE INSERT ON role_threads BEGIN SELECT RAISE(ABORT, 'broken role prep'); END;");
    assert!(
        install(&f, &b)
            .unwrap_err()
            .to_string()
            .contains("broken role prep")
    );
    assert!(changes(&f, &cursor).1.is_empty());
    f.sql("DROP TRIGGER fail_prepare;");
    assert_eq!(
        f.engine
            .with_store(|store| Ok(store.role_grants().cloned().collect::<Vec<_>>()))
            .unwrap(),
        vec![a.clone()]
    );

    f.sql("CREATE TRIGGER fail_archive BEFORE UPDATE ON role_threads BEGIN SELECT RAISE(ABORT, 'broken archive'); END;");
    f.engine
        .with_store(|store| {
            assert_eq!(store.remove_role(WORKSPACE), Some(a.clone()));
            assert_eq!(store.role_grant(WORKSPACE), None);
            Ok(())
        })
        .unwrap();
    assert!(
        f.as_actor(&f.a, messages(&a.channel_id, None, 1))
            .unwrap_err()
            .is::<ChannelAccessLost>()
    );
    assert!(
        f.list(&f.user)
            .into_iter()
            .find(|c| c.id == a.channel_id)
            .unwrap()
            .role_thread
            .unwrap()
            .archived
    );
    assert!(
        catalog(&f, CatalogRead::Changes(&cursor))
            .unwrap_err()
            .to_string()
            .contains("broken archive")
    );
    f.sql("DROP TRIGGER fail_archive;");
    let (cursor, archived) = changes(&f, &cursor);
    assert!(
        matches!(archived.as_slice(), [ChannelCatalogChange::Upsert { channel }]
        if channel.id == a.channel_id && channel.role_thread.unwrap().archived)
    );

    install(&f, &b).unwrap();
    let body = posted(
        f.as_actor(&f.b, send(&b.channel_id, post("before-recovery")))
            .unwrap(),
    );
    let (cursor, _) = changes(&f, &cursor);
    let f = f.reopen();
    f.engine.set_launch_liveness(|_| true);
    assert!(
        f.engine
            .with_store(|store| Ok(store.role_grants().next().is_none()))
            .unwrap()
    );
    assert!(
        f.as_actor(&f.b, fetch(&b.channel_id, &body))
            .unwrap_err()
            .is::<ChannelAccessLost>()
    );
    let ChannelResponse::Message { message } = f.request(fetch(&b.channel_id, &body)).unwrap()
    else {
        panic!("recovered user's archive");
    };
    assert_eq!(message.message, body);
    assert_eq!(message.current_delegation, None);
    let (_, event) = changes(&f, &cursor);
    assert!(
        matches!(event.as_slice(), [ChannelCatalogChange::Upsert { channel }]
        if channel.id == b.channel_id && channel.role_thread.unwrap().archived)
    );
}

#[test]
fn legacy_coordinator_names_project_distinctly_without_changing_channel_access() {
    let f = Fixture::new();
    f.engine.set_launch_liveness(|_| true);
    let a = grant(&f.a, "launch-a", "private-role");
    install(&f, &a).unwrap();

    let legacy: Vec<_> = [
        "#coordinator",
        "Coordinator",
        "\u{2003}#COORDINATOR\u{2003}",
    ]
    .into_iter()
    .enumerate()
    .map(|(i, name)| {
        let id = f.create(
            &f.user,
            WORKSPACE,
            MembershipMode::Explicit,
            vec![f.a.id.clone()],
            quiet(),
        );
        f.engine
            .with_store(|store| {
                store.connection.execute(
                    "UPDATE channels SET name=?2 WHERE id=?1",
                    rusqlite::params![id.as_ref(), name],
                )?;
                Ok(())
            })
            .unwrap();
        let message = posted(
            f.as_actor(&f.a, send(&id, post(&format!("legacy-{i}"))))
                .unwrap(),
        );
        (id, name, message)
    })
    .collect();

    let ChannelResponse::CatalogSnapshot { channels, .. } = f
        .engine
        .catalog_request(
            CatalogRead::Snapshot(None),
            f.user.id.as_ref(),
            20,
            0,
            || Ok([WORKSPACE.to_owned()].into()),
            || false,
        )
        .unwrap()
    else {
        panic!("catalog snapshot");
    };
    let listed = f.list(&f.a);
    for view in [&channels, &listed] {
        let role = view
            .iter()
            .find(|channel| channel.id == a.channel_id)
            .unwrap();
        assert_eq!(role.name, "#coordinator");
        assert!(role.role_thread.is_some());
        for (id, raw, _) in &legacy {
            let ordinary = view.iter().find(|channel| channel.id == *id).unwrap();
            assert_eq!(ordinary.name, format!("{raw} (legacy)"));
            assert_eq!(ordinary.role_thread, None);
            assert_eq!(ordinary.membership, MembershipMode::Explicit);
        }
    }
    for (id, _, message) in &legacy {
        let ChannelResponse::Message { message: read } =
            f.as_actor(&f.a, fetch(id, message)).unwrap()
        else {
            panic!("legacy exact read");
        };
        assert_eq!(read.message, *message);
        assert!(
            f.as_actor(&f.b, fetch(id, message))
                .unwrap_err()
                .is::<ChannelAccessLost>()
        );
    }
}

#[test]
fn version_seventeen_upgrade_retries_archive_recovery_without_rewriting_settled_batches() {
    let f = Fixture::new();
    f.engine.set_launch_liveness(|_| true);
    let a = grant(&f.a, "launch-a", "recover-a");
    let other = RoleGrant {
        workspace_id: OTHER_WORKSPACE.into(),
        ..grant(&f.b, "launch-b", "recover-b")
    };
    install(&f, &a).unwrap();
    install(&f, &other).unwrap();
    let settled = f.wake_claim("settled-before-upgrade", 1);
    f.request(send_user(&a.channel_id, post("settled"), Vec::new()))
        .unwrap();
    claim_for(&f, &f.a, &settled).unwrap();
    assert!(
        f.settle(&settled, "failed", Some("native rejection"), || Ok(()))
            .unwrap()
    );
    let durable_settlement = f.wake_record(settled.batch_id);

    let unsettled = f.wake_claim("unsettled-before-upgrade", 2);
    f.request(send_user(&a.channel_id, post("unsettled"), Vec::new()))
        .unwrap();
    claim_for(&f, &f.a, &unsettled).unwrap();
    let queued = posted(
        f.request(send_user(&a.channel_id, post("queued"), Vec::new()))
            .unwrap(),
    );
    let catalog = |f: &Fixture, read| {
        f.engine.catalog_request(
            read,
            f.user.id.as_ref(),
            20,
            0,
            || Ok([WORKSPACE.to_owned(), OTHER_WORKSPACE.to_owned()].into()),
            || false,
        )
    };
    let ChannelResponse::CatalogSnapshot { cursor, .. } =
        catalog(&f, CatalogRead::Snapshot(None)).unwrap()
    else {
        panic!("catalog snapshot");
    };
    f.engine
        .with_store(|store| {
            assert_eq!(store.remove_role(WORKSPACE), Some(a.clone()));
            Ok(())
        })
        .unwrap();
    // Restore the old trigger's broad batch update and simulate an archive
    // storage failure during the first open. Both migration and reporting must retry.
    f.sql(
        "DROP INDEX unsettled_batches_by_channel;
         DROP TRIGGER catalog_role_thread_archived;
         CREATE TRIGGER catalog_role_thread_archived AFTER UPDATE OF archive_reported ON role_threads
         BEGIN
             UPDATE channel_batches SET revoked=1 WHERE channel_id=NEW.channel_id AND revoked=0;
         END;
         CREATE TRIGGER fail_recovery BEFORE UPDATE ON role_threads
         BEGIN SELECT RAISE(ABORT, 'blocked archive recovery'); END;
         CREATE TRIGGER preserve_settled BEFORE UPDATE ON channel_batches WHEN OLD.outcome IS NOT NULL
         BEGIN SELECT RAISE(ABORT, 'settled wake rewritten'); END;
         DROP TABLE post_reply_acks;
         PRAGMA user_version=17;",
    );
    let f = f.reopen();
    assert!(
        catalog(&f, CatalogRead::Changes(&cursor))
            .unwrap_err()
            .to_string()
            .contains("blocked archive recovery")
    );
    {
        let connection =
            rusqlite::Connection::open(f.root.path().join("channels.sqlite3")).unwrap();
        let version: u64 = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 17);
        connection
            .execute_batch("DROP TRIGGER fail_recovery;")
            .unwrap();
    }
    let ChannelResponse::CatalogChanges {
        cursor,
        changes,
        more: false,
    } = catalog(&f, CatalogRead::Changes(&cursor)).unwrap()
    else {
        panic!("catalog changes after upgrade");
    };
    let archives: BTreeSet<_> = changes
        .into_iter()
        .map(|change| match change {
            ChannelCatalogChange::Upsert { channel } if channel.role_thread.unwrap().archived => {
                channel.id
            }
            _ => panic!("recovery emitted unrelated catalog change"),
        })
        .collect();
    assert_eq!(archives, BTreeSet::from([a.channel_id, other.channel_id]));
    assert_eq!(f.wake_record("settled-before-upgrade"), durable_settlement);
    assert_eq!(
        f.wake_record("unsettled-before-upgrade"),
        (true, Some("unknown".into()), None)
    );
    assert!(!f.work(&queued.id)[0].3);
    let f = f.reopen();
    assert!(matches!(
        catalog(&f, CatalogRead::Changes(&cursor)).unwrap(),
        ChannelResponse::CatalogChanges { changes, more: false, .. } if changes.is_empty()
    ));
}

fn desk_defaults(f: &Fixture) -> ChannelSettings {
    f.engine.provision([WORKSPACE]);
    f.list(&f.user)
        .into_iter()
        .find(|channel| channel.name == "#desk")
        .unwrap()
        .settings
}

#[test]
fn default_desk_agent_posts_notify_the_user_and_add_only_the_coordinator() {
    let f = Fixture::new();
    let desk = f.wide(desk_defaults(&f));
    let attention = (String::new(), None, false, true);
    let woken = |actor: &Participant, launch: &str| {
        (actor.id.0.clone(), Some(launch.to_owned()), true, true)
    };

    // Vacant role: the user is told, and nobody is woken instead.
    let vacant = posted(f.as_actor(&f.a, send(&desk, post("vacant"))).unwrap());
    assert_eq!(f.work(&vacant.id), std::slice::from_ref(&attention));
    assert_eq!(vacant.coordinator_addressee, None);

    install(&f, &grant(&f.b, "launch-b", "one")).unwrap();
    for intent in [PostIntent::Note, PostIntent::Report, PostIntent::Question] {
        for mentioned in [false, true] {
            let mut direct = post(&format!("{intent:?}-{mentioned}"));
            direct.intent = intent;
            if mentioned {
                direct.mentions.push(f.b.id.clone());
            }
            let request = send(&desk, direct);
            let receipt = f.as_actor(&f.a, request.clone()).unwrap();
            assert_eq!(f.as_actor(&f.a, request).unwrap(), receipt);
            let message = posted(receipt);
            assert_eq!(
                f.work(&message.id),
                [attention.clone(), woken(&f.b, "launch-b")]
            );
            assert_eq!(message.mentions, std::slice::from_ref(&f.b.id));
            assert_eq!(message.coordinator_addressee, Some(f.b.clone()));
        }
    }

    // The Coordinator doesn't wake itself, but can still address someone else.
    let own = posted(f.as_actor(&f.b, send(&desk, post("own"))).unwrap());
    assert_eq!(f.work(&own.id), std::slice::from_ref(&attention));
    let mut directed = post("own-directed");
    directed.mentions.push(f.a.id.clone());
    let directed = posted(f.as_actor(&f.b, send(&desk, directed)).unwrap());
    assert_eq!(
        f.work(&directed.id),
        [attention.clone(), woken(&f.a, "launch-a")]
    );

    // A reply to the Coordinator is one wake, not two.
    let mut reply = post("reply");
    reply.reply_to = Some(own.id);
    let reply = posted(f.as_actor(&f.a, send(&desk, reply)).unwrap());
    assert_eq!(
        f.work(&reply.id),
        [attention.clone(), woken(&f.b, "launch-b")]
    );

    // A replaced holder no longer receives posts.
    install(&f, &grant(&f.a, "launch-a", "two")).unwrap();
    let replaced = posted(f.as_actor(&f.a, send(&desk, post("replaced"))).unwrap());
    assert_eq!(f.work(&replaced.id), [attention]);

    // User posts keep their own policy and never notify the user.
    let user = posted(f.request(send(&desk, post("from-user"))).unwrap());
    assert_eq!(f.work(&user.id), [woken(&f.a, "launch-a")]);
}

#[test]
fn coordinator_notes_in_the_private_user_thread_notify_the_user() {
    let f = Fixture::new();
    f.engine.set_launch_liveness(|id| id == "launch-a");
    let a = grant(&f.a, "launch-a", "one");
    install(&f, &a).unwrap();

    let note = posted(f.as_actor(&f.a, send(&a.channel_id, post("note"))).unwrap());
    let attention = f.work(&note.id);
    assert_eq!(attention.len(), 1);
    assert_eq!(attention[0].1, None);

    let own = posted(f.request(send(&a.channel_id, post("from-user"))).unwrap());
    assert!(
        f.work(&own.id)
            .iter()
            .all(|(_, launch, ..)| launch.is_some())
    );
}

#[test]
fn default_desk_adds_the_coordinator_to_explicit_targets_without_scanning_the_roster() {
    use super::super::{ChannelRoutes, RosterScope};

    let f = Fixture::new();
    let desk = f.wide(desk_defaults(&f));
    let third = Participant {
        id: ParticipantId("participant-c".into()),
        ..f.a.clone()
    };
    install(&f, &grant(&f.b, "launch-b", "one")).unwrap();
    let fence = std::sync::Mutex::new(());
    let send_as_a = |request, scopes: &std::cell::RefCell<Vec<String>>, holder_live: bool| {
        f.engine
            .request_routed(
                request,
                |workspace, scope| {
                    let mut authority = f.authority(&f.a, workspace)?;
                    authority.participants.push(WorkspaceParticipant {
                        actor: third.clone(),
                        launch_id: Some("launch-c".into()),
                        binding_revision: 1,
                        model: None,
                    });
                    scopes.borrow_mut().push(match scope {
                        RosterScope::Workspace => "workspace".into(),
                        RosterScope::Tenure(launch) => format!("tenure {launch}"),
                        _ => "caller".into(),
                    });
                    if let RosterScope::Tenure(launch) = scope {
                        authority.participants.retain(|entry| {
                            holder_live && entry.launch_id.as_deref() == Some(launch)
                        });
                    }
                    Ok(authority)
                },
                |_| true,
                || false,
                ChannelRoutes {
                    workspace: None,
                    exact_mentions: None,
                    publish: &|_| {},
                    binding_live: &|_, _| true,
                    direct_peer: &|_| Ok(None),
                    fence_user_mentions: &|_, _| Ok(fence.lock().unwrap()),
                },
            )
            .unwrap()
            .0
    };
    let recipients = |message: &MessageSummary| {
        f.work(&message.id)
            .into_iter()
            .map(|(id, ..)| id)
            .collect::<Vec<_>>()
    };

    let mut directed = post("directed");
    directed.mentions.push(third.id.clone());
    let directed = posted(send_as_a(send(&desk, directed), &Default::default(), true));
    assert_eq!(
        recipients(&directed),
        ["", f.b.id.as_ref(), third.id.as_ref()]
    );

    let scopes = std::cell::RefCell::default();
    let plain = posted(send_as_a(send(&desk, post("plain")), &scopes, true));
    assert_eq!(recipients(&plain), ["", f.b.id.as_ref()]);
    assert_eq!(*scopes.borrow(), ["caller", "tenure launch-b"]);

    // An ineligible holder is skipped without a broadcast or a roster scan.
    scopes.borrow_mut().clear();
    let unbound = posted(send_as_a(send(&desk, post("unbound")), &scopes, false));
    assert_eq!(recipients(&unbound), [""]);
    assert!(scopes.borrow().iter().all(|scope| scope != "workspace"));
}

#[test]
fn upgrade_extends_only_released_default_desks() {
    let released = |user_wake| ChannelSettings {
        user_wake,
        agent_wake: WakePolicy::AddressedOnly,
        attention_questions: true,
        attention_reports: true,
        ..ChannelSettings::default()
    };
    let custom = ChannelSettings {
        attention_reports: false,
        ..released(WakePolicy::CoordinatorFirst)
    };
    for (saved, upgraded) in [
        (released(WakePolicy::AddressedOrAll), true),
        (released(WakePolicy::CoordinatorFirst), true),
        (released(WakePolicy::AddressedOnly), false),
        (custom, false),
    ] {
        let f = Fixture::new();
        desk_defaults(&f);
        let find = |f: &Fixture, name: &str| {
            f.list(&f.user)
                .into_iter()
                .find(|channel| channel.name == name)
                .unwrap()
        };
        let desk = find(&f, "#desk");
        let team = find(&f, "#team");
        let other = f.wide(saved);
        f.request(ChannelRequest::SetSettings {
            channel_id: desk.id.clone(),
            settings: saved,
        })
        .unwrap();
        let old = posted(f.as_actor(&f.a, send(&desk.id, post("old-note"))).unwrap());
        f.sql("PRAGMA user_version=23;");
        let f = f.reopen();
        assert_eq!(
            find(&f, "#desk").settings,
            ChannelSettings {
                attention_notes: upgraded,
                agent_wake_coordinator: upgraded,
                ..saved
            }
        );
        assert_eq!(find(&f, "#team").settings, team.settings);
        assert_eq!(find(&f, "ordinary").id, other);
        assert_eq!(find(&f, "ordinary").settings, saved);
        assert!(f.work(&old.id).is_empty());

        // A later opt-out isn't upgraded again.
        f.request(ChannelRequest::SetSettings {
            channel_id: desk.id.clone(),
            settings: saved,
        })
        .unwrap();
        let f = f.reopen();
        assert_eq!(find(&f, "#desk").settings, saved);
    }
}
