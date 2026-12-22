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
use crate::channels::{EventRoutes, NewEvent};
use anyhow::Context;
use bkpr_protocol::channels::ChannelEvent;
use rusqlite::OptionalExtension;
use sha2::Digest;

pub(super) const NAME: &str = "#events";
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
    /// Posts, dedupe identities and wake work commit together. Returns the number of
    /// new posts; a closed workspace records nothing.
    pub(crate) fn publish_events(
        &mut self,
        workspace: &str,
        events: &[&NewEvent],
        routes: &EventRoutes<'_>,
    ) -> Result<usize> {
        self.provision([workspace])?;
        let (id, channel) = self
            .connection
            .query_row(
                "SELECT id,workspace_id,name,workspace_wide,settings,last_sequence,
                        change_sequence,0,0
                 FROM channels WHERE workspace_id=?1 AND name=?2",
                [workspace, NAME],
                |row| Ok((ChannelId(row.get(0)?), StoredChannel::read(row, 1)?)),
            )
            .context("read workspace events channel")?;
        let mut fresh = Vec::new();
        for (index, event) in events.iter().enumerate() {
            let key = request_key(workspace, &event.id);
            let recorded = self
                .connection
                .query_row(
                    "SELECT 1 FROM posts WHERE author_id=?1 AND request_key=?2",
                    [AUTHOR_ID, &key],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if !recorded && !fresh.iter().any(|(_, _, other)| *other == key) {
                fresh.push((index, *event, key));
            }
        }
        if fresh.is_empty() {
            return Ok(0);
        }
        let members = self.members_if_explicit(&id, &channel)?;
        let mut reclaimed = false;
        let (guard, recipients) = loop {
            // Pins the selected launches and bindings until posts and wakes commit.
            let Some(guard) = optional_wake_access((routes.fence)(workspace, &[]))? else {
                return Ok(0);
            };
            let mut recipients = Vec::with_capacity(fresh.len());
            for (index, _, _) in &fresh {
                let mut selected = (routes.recipients)(*index)?;
                selected.retain(|entry| {
                    entry.actor.kind == ParticipantKind::Agent
                        && entry.launch_id.is_some()
                        && member(&entry.actor, members.as_deref())
                });
                recipients.push(selected);
            }
            let wanted: usize = recipients.iter().map(Vec::len).sum();
            if wanted <= self.wake_capacity()? {
                break (guard, recipients);
            }
            if reclaimed {
                // The record is still useful. Never pretend these wakes were queued.
                crate::diagnostics::record("channels.events", None, "wake capacity exhausted");
                recipients.iter_mut().for_each(Vec::clear);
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
        for (offset, ((_, event, key), selected)) in fresh.iter().zip(&recipients).enumerate() {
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
            published.extend(wakes);
        }
        tx.commit()?;
        if !published.is_empty() {
            (routes.publish)(&published);
        }
        drop(guard);
        Ok(fresh.len())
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
