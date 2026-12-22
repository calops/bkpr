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
        let lock = Mutex::new(());
        let woken = std::cell::RefCell::new(Vec::new());
        self.engine
            .publish_events(
                workspace,
                events,
                &|| false,
                &|workspace| workspace != "closed",
                &EventRoutes {
                    recipients: &|_| {
                        let mut entries = self.authority(&self.user, WORKSPACE)?.participants;
                        // The user stays in the candidates to prove events cannot select them.
                        entries.retain(|entry| {
                            entry
                                .launch_id
                                .as_deref()
                                .is_none_or(|launch| targets.contains(&launch))
                        });
                        Ok(entries)
                    },
                    binding_live: &|_, _| true,
                    fence: &|_, _| Ok(lock.lock().unwrap()),
                    publish: &|wakes| {
                        woken
                            .borrow_mut()
                            .extend(wakes.iter().map(|wake| wake.launch.to_owned()));
                    },
                },
            )
            .unwrap();
        woken.into_inner()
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
