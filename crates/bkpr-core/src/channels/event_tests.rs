use super::*;
use crate::channels::{EventRoutes, NewEvent};
use std::sync::Mutex;

fn event(id: &str) -> NewEvent {
    NewEvent {
        kind: EVENT_PULL_REQUEST_MERGED,
        id: id.into(),
        url: Some("https://github.com/owner/repo/pull/12".into()),
        text: "**Pull request merged** into `main`".into(),
    }
}

impl Fixture {
    /// Publish and return the launches handed to native delivery after commit.
    fn publish(&self, workspace: &str, events: &[&NewEvent], targets: &[&str]) -> Vec<String> {
        let (woken, deferred, _) = self.publish_each(workspace, events, |_| targets);
        assert!(deferred.is_empty());
        woken
    }

    /// Also returns the deferred indexes and how often recipients were resolved.
    fn publish_each<'a>(
        &self,
        workspace: &str,
        events: &[&NewEvent],
        targets: impl Fn(usize) -> &'a [&'a str],
    ) -> (Vec<String>, Vec<usize>, usize) {
        let scans = Cell::new(0);
        let lock = Mutex::new(());
        let commit = Mutex::new(());
        let woken = std::cell::RefCell::new(Vec::new());
        let published = self
            .engine
            .publish_events(
                workspace,
                events,
                &|| false,
                &|workspace| workspace != "closed",
                &EventRoutes {
                    recipients: &|indexes, _| {
                        scans.set(scans.get() + 1);
                        indexes
                            .iter()
                            .map(|index| {
                                let mut entries =
                                    self.authority(&self.user, WORKSPACE)?.participants;
                                // The user stays to prove events cannot select them.
                                entries.retain(|entry| {
                                    entry
                                        .launch_id
                                        .as_deref()
                                        .is_none_or(|launch| targets(*index).contains(&launch))
                                });
                                Ok(entries)
                            })
                            .collect()
                    },
                    binding_live: &|_, _| true,
                    fence: &|_, _| Ok(lock.lock().unwrap()),
                    commit: &|_| Ok(commit.lock().unwrap()),
                    publish: &|wakes| {
                        assert!(commit.try_lock().is_err(), "wakes stay inside the fence");
                        woken
                            .borrow_mut()
                            .extend(wakes.iter().map(|wake| wake.launch.to_owned()));
                    },
                },
            )
            .unwrap();
        (woken.into_inner(), published.deferred, scans.get())
    }

    fn events(&self) -> ChannelSummary {
        self.list(&self.user)
            .into_iter()
            .find(|channel| channel.name == "#events")
            .unwrap()
    }

    fn event_history(&self, actor: &Participant, supports_events: bool) -> Vec<ChannelMessage> {
        let ChannelResponse::History { messages, .. } = self
            .as_actor(
                actor,
                ChannelRequest::History {
                    channel_id: self.events().id,
                    before: None,
                    after: None,
                    limit: 8,
                    supports_file_attachments: true,
                    supports_attachment_spans: false,
                    supports_events,
                    supports_questions: false,
                },
            )
            .unwrap()
        else {
            panic!("history reply")
        };
        messages
    }
}

#[test]
fn events_are_recorded_once_and_wake_only_verified_agents_without_attention() {
    let f = Fixture::new();
    assert_eq!(
        f.publish(WORKSPACE, &[&event("pr-12")], &["launch-a"]),
        ["launch-a"]
    );
    let channel = f.events();
    assert_eq!(channel.membership, MembershipMode::WorkspaceWide);
    assert!(!channel.unread_attention);

    let messages = f.event_history(&f.b, true);
    let [message] = messages.as_slice() else {
        panic!("one event: {messages:?}")
    };
    assert_eq!(message.message.author.kind, ParticipantKind::System);
    assert_eq!(message.message.event.as_ref().unwrap().id, "pr-12");
    assert_eq!(
        f.work(&message.message.id),
        [(
            f.a.id.as_ref().to_owned(),
            Some("launch-a".to_owned()),
            true,
            true
        )]
    );

    // Neither another observation, another recipient nor a daemon restart repeats it.
    assert!(
        f.publish(WORKSPACE, &[&event("pr-12")], &["launch-b"])
            .is_empty()
    );
    let f = f.reopen();
    assert!(
        f.publish(
            WORKSPACE,
            &[&event("pr-12"), &event("pr-13"), &event("pr-13")],
            &[]
        )
        .is_empty()
    );
    let ids: Vec<_> = f
        .event_history(&f.a, true)
        .into_iter()
        .map(|message| message.message.event.unwrap().id)
        .collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&"pr-12".into()) && ids.contains(&"pr-13".into()));
}

#[test]
fn event_identity_is_scoped_to_its_workspace_and_closed_workspaces_record_nothing() {
    let f = Fixture::new();
    for workspace in [WORKSPACE, OTHER_WORKSPACE, "closed"] {
        f.publish(workspace, &[&event("pr-12")], &[]);
    }
    let recorded: Vec<String> = f
        .engine
        .with_store(|store| {
            let mut query = store.connection.prepare(
                "SELECT c.workspace_id FROM posts p JOIN channels c ON c.id=p.channel_id
                 ORDER BY 1",
            )?;
            Ok(query
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        })
        .unwrap();
    assert_eq!(recorded, [WORKSPACE, OTHER_WORKSPACE]);
}

#[test]
fn preexisting_events_channel_keeps_members_and_policy_and_limits_event_wakes() {
    let f = Fixture::new();
    let channel = f.events();
    let custom = ChannelSettings {
        agent_wake: WakePolicy::All,
        ..quiet()
    };
    f.request(ChannelRequest::SetSettings {
        channel_id: channel.id.clone(),
        settings: custom,
    })
    .unwrap();
    f.request(ChannelRequest::SetMembership {
        channel_id: channel.id.clone(),
        membership: MembershipMode::Explicit,
        members: vec![f.a.id.clone()],
    })
    .unwrap();
    let f = f.reopen();
    assert_eq!(
        f.publish(WORKSPACE, &[&event("pr-12")], &["launch-a", "launch-b"]),
        ["launch-a"]
    );
    let after = f.events();
    assert_eq!(after.id, channel.id);
    assert_eq!(after.settings, custom);
    assert_eq!(after.membership, MembershipMode::Explicit);
}

#[test]
fn ordinary_posts_in_events_keep_their_author_and_wake_nobody() {
    let f = Fixture::new();
    let mut lookalike = post("forged");
    lookalike.text = event("pr-12").text;
    let message = posted(f.as_actor(&f.a, send(&f.events().id, lookalike)).unwrap());
    assert_eq!(message.author, f.a);
    assert_eq!(message.event, None);
    assert!(f.work(&message.id).is_empty());
    // The real event is still recorded after a lookalike.
    f.publish(WORKSPACE, &[&event("pr-12")], &[]);
    assert_eq!(f.event_history(&f.a, true).len(), 2);
}

#[test]
fn legacy_readers_receive_a_decodable_event_projection() {
    let f = Fixture::new();
    f.publish(WORKSPACE, &[&event("pr-12")], &[]);
    let message = f.event_history(&f.user, false).remove(0);
    assert_eq!(message.message.author.kind, ParticipantKind::Agent);
    assert_eq!(message.message.author.display_name, "Bkpr");
    assert_eq!(message.message.event, None);
    assert_eq!(message.text, event("pr-12").text);
}

#[test]
fn events_that_do_not_fit_are_deferred_whole_and_recorded_later() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    posted(f.as_actor(&f.a, send(&channel, post("parent"))).unwrap());
    f.sql(
        "WITH RECURSIVE fill(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM fill WHERE x<4095)
         INSERT INTO notification_work(channel_id,message_id,participant_id,launch_id,addressed)
         SELECT p.channel_id,p.id,'queued-'||x,'full-queue',0 FROM fill CROSS JOIN posts p;",
    );
    let events = ["both", "one", "none", "late"].map(event);
    let events = events.each_ref();
    let targets = |index| -> &[&str] {
        match index {
            0 => &["launch-a", "launch-b"],
            1 | 3 => &["launch-a"],
            _ => &[],
        }
    };
    let (woken, deferred, _) = f.publish_each(WORKSPACE, &events, targets);
    assert_eq!(woken, ["launch-a"]);
    assert_eq!(deferred, [0, 3]);
    let ids = |f: &Fixture| -> Vec<_> {
        f.event_history(&f.a, true)
            .into_iter()
            .map(|message| message.message.event.unwrap().id)
            .collect()
    };
    assert_eq!(ids(&f).len(), 2);

    f.sql("DELETE FROM notification_work WHERE launch_id='full-queue'");
    let (woken, deferred, _) = f.publish_each(WORKSPACE, &events, targets);
    assert_eq!(woken.len(), 3);
    assert!(deferred.is_empty());
    assert_eq!(ids(&f).len(), 4);
}

#[test]
fn many_events_resolve_their_recipients_once() {
    let f = Fixture::new();
    let events: Vec<_> = (0..200)
        .map(|index| event(&format!("job-{index}")))
        .collect();
    let events: Vec<_> = events.iter().collect();
    let (woken, deferred, scans) = f.publish_each(WORKSPACE, &events, |_| &["launch-a"]);
    assert_eq!((woken.len(), scans), (200, 1));
    assert!(deferred.is_empty());
}

#[test]
fn a_users_channel_displayed_as_events_is_used_as_is() {
    let f = Fixture::new();
    let original = f.events();
    let custom = ChannelSettings {
        agent_wake: WakePolicy::All,
        ..quiet()
    };
    f.request(ChannelRequest::SetSettings {
        channel_id: original.id.clone(),
        settings: custom,
    })
    .unwrap();
    f.request(ChannelRequest::SetMembership {
        channel_id: original.id.clone(),
        membership: MembershipMode::Explicit,
        members: vec![f.a.id.clone()],
    })
    .unwrap();
    // As an older daemon would have stored a channel the user named `events`.
    f.sql(&format!(
        "UPDATE channels SET name='events' WHERE id='{}'",
        original.id.as_ref()
    ));
    let f = f.reopen();
    assert_eq!(
        f.publish(WORKSPACE, &[&event("pr-12")], &["launch-a", "launch-b"]),
        ["launch-a"]
    );
    let displayed = |f: &Fixture| -> Vec<_> {
        f.list(&f.user)
            .into_iter()
            .filter(|channel| channel.name.ends_with("events"))
            .collect()
    };
    let [channel] = displayed(&f).try_into().unwrap();
    assert_eq!((&channel.id, channel.last_sequence), (&original.id, 1));
    assert_eq!(channel.settings, custom);
    assert_eq!(channel.membership, MembershipMode::Explicit);
    for name in ["events", "#events"] {
        let created = f.request(ChannelRequest::Create {
            workspace_id: WORKSPACE.into(),
            name: name.into(),
            membership: MembershipMode::WorkspaceWide,
            members: Vec::new(),
            settings: quiet(),
        });
        assert!(created.is_err(), "{name}");
    }

    // With both spellings already stored, the exact one wins and neither changes.
    f.sql(&format!(
        "INSERT INTO channels(id,workspace_id,name,workspace_wide,settings)
         SELECT 'exact',workspace_id,'#events',1,settings FROM channels WHERE id='{}'",
        original.id.as_ref()
    ));
    let f = f.reopen();
    f.publish(WORKSPACE, &[&event("pr-13")], &[]);
    let mut both: Vec<_> = displayed(&f)
        .into_iter()
        .map(|channel| (channel.name, channel.membership, channel.last_sequence))
        .collect();
    both.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        both,
        [
            ("#events".into(), MembershipMode::WorkspaceWide, 1),
            ("events".into(), MembershipMode::Explicit, 1)
        ]
    );
}

#[test]
fn a_closing_workspace_defers_events_until_the_closure_is_decided() {
    let f = Fixture::new();
    let lock = Mutex::new(());
    let merged = event("pr-12");
    let published = f
        .engine
        .publish_events(
            WORKSPACE,
            &[&merged],
            &|| false,
            &|_| true,
            &EventRoutes {
                recipients: &|_, _| unreachable!("closing workspace"),
                binding_live: &|_, _| true,
                fence: &|_, _| Err(crate::channels::ChannelAccessLost.into()),
                commit: &|_| Ok(lock.lock().unwrap()),
                publish: &|_| unreachable!("closing workspace"),
            },
        )
        .unwrap();
    assert_eq!(published.deferred, [0]);
    // The closure failed, so the workspace still gets its event.
    assert_eq!(
        f.publish(WORKSPACE, &[&merged], &["launch-a"]),
        ["launch-a"]
    );
}

/// Stores from before and after the desk defaults changed gain events without losing
/// saved policy or waiting attention.
#[test]
fn older_stores_gain_events_and_keep_desk_policy_and_attention() {
    let released = ChannelSettings {
        user_wake: WakePolicy::CoordinatorFirst,
        agent_wake: WakePolicy::AddressedOnly,
        attention_questions: true,
        attention_reports: true,
        ..ChannelSettings::default()
    };
    let current = ChannelSettings {
        attention_notes: true,
        agent_wake_coordinator: true,
        ..released
    };
    let custom = ChannelSettings {
        attention_reports: false,
        ..released
    };
    for (version, saved, kept) in [
        (23, released, current),
        (23, custom, custom),
        (24, current, current),
        (24, custom, custom),
        // Opted out after the defaults changed.
        (24, released, released),
    ] {
        let f = Fixture::new();
        f.engine.provision([WORKSPACE]);
        let desk = |f: &Fixture| {
            f.list(&f.user)
                .into_iter()
                .find(|channel| channel.name == "#desk")
                .unwrap()
        };
        let id = desk(&f).id;
        f.request(ChannelRequest::SetSettings {
            channel_id: id.clone(),
            settings: saved,
        })
        .unwrap();
        let mut question = post("question");
        question.intent = PostIntent::Question;
        let question = posted(f.as_actor(&f.a, send(&id, question)).unwrap());
        let waiting = f.work(&question.id);
        assert!(!waiting.is_empty());
        // Neither version had the channel.
        f.sql(&format!(
            "DELETE FROM channels WHERE name='#events'; PRAGMA user_version={version};"
        ));

        let f = f.reopen();
        f.engine.provision([WORKSPACE]);
        assert_eq!(desk(&f).settings, kept, "from {version}");
        assert!(desk(&f).unread_attention);
        assert_eq!(f.work(&question.id), waiting);
        assert_eq!(
            f.publish(WORKSPACE, &[&event("pr-12")], &["launch-a"]),
            ["launch-a"]
        );
        let f = f.reopen();
        assert!(
            f.publish(WORKSPACE, &[&event("pr-12")], &["launch-a"])
                .is_empty()
        );
        assert_eq!(f.event_history(&f.b, true).len(), 1);
        assert_eq!(desk(&f).settings, kept);
    }
}
