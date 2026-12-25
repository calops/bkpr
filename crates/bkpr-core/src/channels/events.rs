//! Durable backend events in each workspace's `#events` channel.
//!
//! This is the only writer of [`ParticipantKind::System`] posts. Targets come from the
//! caller's verified context, never from channel policy, mentions or the post text.
use super::{
    ChannelId, MAX_MENTIONS, MessageId, MessageSummary, Participant, ParticipantId,
    ParticipantKind, PostIntent, Result, Sha256, Store, StoredChannel, WakeTarget,
    WorkspaceParticipant, insert_post, insert_wakes, member, new_id, optional_wake_access,
    unix_time_ms,
};
use crate::channels::{EventRoutes, NewEvent, PublishedEvents};
use anyhow::{Context, ensure};
use bkpr_protocol::channels::ChannelEvent;
use rusqlite::{Connection, OptionalExtension};
use sha2::Digest;

pub(super) const NAME: &str = "#events";
/// Clients display a channel stored under this name exactly like the built-in one.
const UNPREFIXED: &str = "events";

/// Whether clients would display a channel with this stored name as `#events`.
pub(super) fn displayed_as_events(name: &str) -> bool {
    name == NAME || name == UNPREFIXED
}

/// Resolve a built-in name to the workspace's channel, whoever created it.
///
/// A user's own `events` channel stands in for the built-in one. If both spellings
/// exist, the exact one always wins and the other stays an ordinary channel.
pub(super) fn builtin_channel(
    connection: &Connection,
    workspace: &str,
    name: &str,
) -> rusqlite::Result<Option<ChannelId>> {
    let alternate = if name == NAME { UNPREFIXED } else { name };
    connection
        .query_row(
            "SELECT id FROM channels WHERE workspace_id=?1 AND name IN (?2,?3)
             ORDER BY name<>?2 LIMIT 1",
            [workspace, name, alternate],
            |row| Ok(ChannelId(row.get(0)?)),
        )
        .optional()
}
const AUTHOR_ID: &str = "bkpr";

fn request_key(workspace: &str, event: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(workspace.as_bytes());
    digest.update([0]);
    digest.update(event.as_bytes());
    format!("event:{:x}", digest.finalize())
}

impl Store {
    /// Record each event at most once in the workspace and wake only its recipients.
    ///
    /// Posts, dedupe identities and wake work commit together. An event whose wakes
    /// don't all fit is left unrecorded and reported as deferred, never posted without
    /// them. A closing workspace defers everything, since the closure can still fail.
    pub(crate) fn publish_events(
        &mut self,
        workspace: &str,
        events: &[&NewEvent],
        routes: &EventRoutes<'_>,
    ) -> Result<PublishedEvents> {
        self.provision([workspace])?;
        let id = builtin_channel(&self.connection, workspace, NAME)?
            .context("workspace events channel is missing")?;
        let channel = self
            .connection
            .query_row(
                "SELECT workspace_id,name,workspace_wide,settings,last_sequence,
                        change_sequence,0,0
                 FROM channels WHERE id=?1",
                [id.as_ref()],
                |row| StoredChannel::read(row, 0),
            )
            .context("read workspace events channel")?;
        let mut fresh = Vec::new();
        let mut woken = Vec::new();
        for (index, event) in events.iter().enumerate() {
            let key = request_key(workspace, &event.id);
            let recorded = self
                .connection
                .query_row(
                    "SELECT wake_count FROM posts WHERE author_id=?1 AND request_key=?2",
                    [AUTHOR_ID, &key],
                    |row| row.get::<_, u32>(0),
                )
                .optional()?;
            if recorded.is_some_and(|wakes| wakes > 0) {
                woken.push(index);
            }
            if recorded.is_none() && !fresh.iter().any(|(_, _, other)| *other == key) {
                fresh.push((index, *event, key));
            }
        }
        if fresh.is_empty() {
            return Ok(PublishedEvents {
                woken,
                ..PublishedEvents::default()
            });
        }
        let members = self.members_if_explicit(&id, &channel)?;
        let indexes: Vec<_> = fresh.iter().map(|(index, _, _)| *index).collect();
        let mut deferred = Vec::new();
        let mut reclaimed = false;
        let (guard, recipients) = loop {
            // Pins the selected launches and bindings until posts and wakes commit.
            let Some(guard) = optional_wake_access((routes.fence)(workspace, &[]))? else {
                return Ok(PublishedEvents {
                    posts: 0,
                    deferred: indexes,
                    woken,
                });
            };
            let mut recipients = (routes.recipients)(&indexes, self.active_role_grant(workspace))?;
            ensure!(
                recipients.len() == fresh.len(),
                "event recipients do not match their events"
            );
            for selected in &mut recipients {
                selected.retain(|entry| {
                    entry.actor.kind == ParticipantKind::Agent
                        && entry.launch_id.is_some()
                        && member(&entry.actor, members.as_deref())
                });
            }
            let mut capacity = self.wake_capacity()?;
            let wanted: usize = recipients.iter().map(Vec::len).sum();
            if wanted <= capacity {
                break (guard, recipients);
            }
            if reclaimed {
                crate::diagnostics::record("channels.events", None, "wake capacity exhausted");
                let selected = std::mem::take(&mut recipients);
                for (event, selected) in std::mem::take(&mut fresh).into_iter().zip(selected) {
                    if selected.len() <= capacity {
                        capacity -= selected.len();
                        fresh.push(event);
                        recipients.push(selected);
                    } else {
                        deferred.push(event.0);
                    }
                }
                break (guard, recipients);
            }
            // Reconciliation may inspect registry state, so unpin bindings first.
            drop(guard);
            self.reclaim_wake_capacity(routes.binding_live)?;
            reclaimed = true;
        };

        let posted_at_ms = unix_time_ms()?;
        let tx = self.connection.transaction()?;
        let mut published = Vec::new();
        for (offset, ((index, event, key), selected)) in fresh.iter().zip(&recipients).enumerate() {
            let wakes: Vec<_> = selected.iter().map(wake_target).collect();
            let message = MessageSummary {
                id: MessageId(new_id()),
                sequence: channel.last_sequence + 1 + offset as u64,
                author: Participant {
                    id: ParticipantId(AUTHOR_ID.into()),
                    kind: ParticipantKind::System,
                    display_name: "Bkpr".into(),
                },
                posted_at_ms,
                intent: PostIntent::Note,
                mentions: selected
                    .iter()
                    .take(MAX_MENTIONS)
                    .map(|entry| entry.actor.id.clone())
                    .collect(),
                mention_spans: Vec::new(),
                coordinator_addressee: None,
                event: Some(Box::new(ChannelEvent {
                    kind: event.kind.into(),
                    id: event.id.clone(),
                    url: event.url.clone(),
                })),
                reply_to: None,
                attachments: Vec::new(),
                source: None,
                role: None,
            };
            insert_post(
                &tx,
                &id,
                &message,
                key,
                key.as_bytes(),
                &event.text,
                (u32::try_from(wakes.len())?, false, None),
            )?;
            insert_wakes(&tx, &id, &message, &wakes, true)?;
            if !wakes.is_empty() {
                woken.push(*index);
            }
            published.extend(wakes);
        }
        let admitted = (routes.commit)(&|index, actor| {
            fresh.iter().any(|(fresh, _, _)| *fresh == index) && member(actor, members.as_deref())
        })?;
        tx.commit()?;
        if !published.is_empty() {
            (routes.publish)(&published);
        }
        drop(admitted);
        drop(guard);
        Ok(PublishedEvents {
            posts: fresh.len(),
            deferred,
            woken,
        })
    }
}

fn wake_target(entry: &WorkspaceParticipant) -> WakeTarget<'_> {
    WakeTarget {
        launch: entry.launch_id.as_deref().expect("eligible agent launch"),
        binding: entry.binding_revision,
        participant: entry.actor.id.as_ref(),
        addressed: true,
    }
}
