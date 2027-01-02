use super::*;
use crate::channels::{ChannelClaim, ChannelRecipient, WakeTarget};
use bkpr_protocol::channels::{ChannelId, ChannelRequest, MessageId, QuestionAction};

mod direct;

const BATCH_PREFIX: &str = "channel-";
const MCP_PAGE: u16 = 10;

#[derive(Default)]
pub(super) struct ChannelLane {
    pub(super) pending_binding: Option<u64>,
    pub(super) revision: u64,
    pub(super) last_generation: u64,
    pub(super) active: Option<ChannelDispatch>,
}

pub(super) struct ChannelDispatch {
    batch_id: String,
    deadline: Option<u64>,
    generation: u64,
}

impl ChannelLane {
    pub(super) fn availability(state: &AgentState, launch: &Launch) -> (bool, bool, u64) {
        state
            .channel_lanes
            .get(&launch.grant.launch_id)
            .map_or((false, false, 0), |lane| {
                (
                    lane.pending_binding == Some(launch.binding_generation),
                    lane.active.as_ref().is_some_and(|active| {
                        active.deadline.is_none_or(|deadline| now() < deadline)
                    }),
                    lane.revision,
                )
            })
    }
}

impl Agents {
    pub(in crate::registry) fn publish_channel_work(&self, targets: &[WakeTarget<'_>]) {
        let mut state = self.state.lock().unwrap();
        let mut changed = false;
        for target in targets {
            if Self::require_live(&state, target.launch).is_err() {
                continue;
            }
            let lane = if let Some(lane) = state.channel_lanes.get_mut(target.launch) {
                lane
            } else {
                state
                    .channel_lanes
                    .entry(target.launch.to_owned())
                    .or_default()
            };
            if lane
                .pending_binding
                .is_none_or(|binding| binding < target.binding)
            {
                lane.pending_binding = Some(target.binding);
                lane.revision = lane.revision.wrapping_add(1);
                changed = true;
            }
        }
        if changed {
            self.changed.notify_all();
        }
    }

    fn release_channel_dispatch(&self, id: &str, batch: &str, generation: u64) {
        let mut state = self.state.lock().unwrap();
        if let Some(lane) = state.channel_lanes.get_mut(id)
            && lane
                .active
                .as_ref()
                .is_some_and(|active| active.generation == generation && active.batch_id == batch)
        {
            lane.active = None;
            lane.revision = lane.revision.wrapping_add(1);
            self.changed.notify_all();
        }
    }
}

fn recipient(launch: &Launch) -> Result<ChannelRecipient<'_>> {
    Ok(ChannelRecipient {
        launch: &launch.grant.launch_id,
        binding: launch.binding_generation,
        participant: launch
            .channel_participant
            .as_ref()
            .context("no live channel participant")?
            .as_ref(),
    })
}

impl Registry {
    pub(in crate::registry) fn channel_caller_workspace(&self, launch: &Launch) -> Result<String> {
        let state = self.inner.state.lock().unwrap();
        healthy(&state)?;
        state
            .record
            .registry
            .panes
            .iter()
            .find(|pane| pane.id == launch.grant.pane_id)
            .and_then(|pane| pane.workspace_id.clone())
            .context("channel workspace unavailable")
    }

    pub(in crate::registry) fn channel_binding_live(&self, id: &str, binding: u64) -> bool {
        self.inner
            .captures
            .lock()
            .unwrap()
            .launches
            .get(id)
            .is_some_and(|launch| {
                launch.binding_generation == binding
                    && launch.managed.conversation.is_some()
                    && launch.channel_launch_alive()
            })
    }

    pub(super) fn agent_channel_request(
        &self,
        launch: &Launch,
        request: ChannelRequest,
        connected: &dyn Fn() -> bool,
    ) -> Result<Payload> {
        match &request {
            ChannelRequest::List { limit, .. }
            | ChannelRequest::ListMembers { limit, .. }
            | ChannelRequest::History { limit, .. } => ensure!(
                (1..=MCP_PAGE).contains(limit),
                "channel page limit must be between 1 and 10"
            ),
            ChannelRequest::Post { post, .. } => {
                refuse_secret(launch, post, "channel post")?;
            }
            ChannelRequest::ResolveQuestion {
                action: QuestionAction::Withdraw { .. },
                ..
            } => refuse_secret(launch, &request, "question withdrawal")?,
            ChannelRequest::Create { name, .. } => ensure!(
                !name.contains(&launch.grant.token),
                "channel name contains a private capability"
            ),
            ChannelRequest::UploadAttachment { upload, .. } => ensure!(
                upload
                    .alt_text
                    .as_ref()
                    .is_none_or(|text| !text.contains(&launch.grant.token)),
                "channel attachment alt text contains a private capability"
            ),
            ChannelRequest::GetAttachment { .. } | ChannelRequest::ResolveAttachment { .. } => {}
            _ => bail!("unsupported agent channel operation"),
        }
        let attachment = matches!(
            request,
            ChannelRequest::UploadAttachment { .. }
                | ChannelRequest::GetAttachment { .. }
                | ChannelRequest::ResolveAttachment { .. }
        );
        let payload =
            self.request_channels_for(request, Some(launch), connected, ChannelProjection::Agent)?;
        if attachment {
            Ok(payload)
        } else {
            channel_tool_reply(payload).map(Payload::Control)
        }
    }

    pub(super) fn agent_channel_read(
        &self,
        launch: &Launch,
        channel_id: ChannelId,
        message_id: MessageId,
        offset: Option<u32>,
        max_bytes: Option<u32>,
        connected: &dyn Fn() -> bool,
    ) -> Result<Value> {
        let maximum = max_bytes.unwrap_or(2048) as usize;
        ensure!(
            (4..=4096).contains(&maximum),
            "channel body page must be between 4 and 4096 bytes"
        );
        let offset = offset.unwrap_or(0) as usize;
        let workspace = self.channel_caller_workspace(launch)?;
        let request = ChannelRequest::Read {
            supports_attachment_spans: false,
            supports_events: false,
            supports_questions: false,
            supports_file_attachments: true,
            channel_id,
            message_id: message_id.clone(),
        };
        request.validate()?;
        self.inner.channels.with_wake_delivery_store(
            &|| !connected() || self.session_end_requested(),
            &|id| self.delivery_workspace_open(id),
            |store| {
                let result = store.compact_message(
                    request,
                    &|id| {
                        ensure!(id == workspace, crate::channels::ChannelAccessLost);
                        self.channel_authority(id, Some(launch), false, connected)
                    },
                    offset,
                    maximum,
                    Some(&workspace),
                )?;
                self.channel_authority(&workspace, Some(launch), false, connected)?;
                store.record_channel_read(&message_id, recipient(launch)?)?;
                Ok(result)
            },
        )
    }

    fn delivery_workspace_open(&self, workspace: &str) -> bool {
        workspace_exists(&self.inner.state.lock().unwrap(), workspace)
    }

    pub(super) fn agent_channel_wake_lookup(
        &self,
        launch: &Launch,
        batch_id: String,
        max_body_bytes: Option<u32>,
        include_source: bool,
        connected: &dyn Fn() -> bool,
    ) -> Result<Value> {
        ensure!(
            batch_id
                .strip_prefix(BATCH_PREFIX)
                .is_some_and(|id| id.len() == 36 && Uuid::parse_str(id).is_ok()),
            "channel wake unavailable"
        );
        ensure!(
            max_body_bytes.is_none_or(|maximum| (4..=4096).contains(&maximum)),
            "channel body page must be between 4 and 4096 bytes"
        );
        let workspace = self.channel_caller_workspace(launch)?;
        let source_workspace = include_source.then_some(workspace.as_str());
        self.inner.channels.with_wake_delivery_store(
            &|| !connected() || self.session_end_requested(),
            &|workspace| self.delivery_workspace_open(workspace),
            |store| {
                let reply = store.channel_wake_lookup(
                    recipient(launch)?,
                    batch_id,
                    max_body_bytes.map(|maximum| maximum as usize),
                    Some(&workspace),
                    source_workspace,
                    crate::channels::ChannelWakeAccess {
                        admit: &|workspace| {
                            self.channel_authority(workspace, Some(launch), false, connected)
                        },
                        author_mention: &|workspace, author| {
                            self.channel_author_mention(workspace, launch, author)
                        },
                        connected,
                    },
                )?;
                ensure!(
                    (!include_source && max_body_bytes.is_none()) || connected(),
                    "channel request disconnected"
                );
                Ok(reply)
            },
        )
    }

    pub(super) fn claim_channel_wake(
        &self,
        launch: &Launch,
        peer: &Peer,
        receiver: &Receiver,
        connected: &dyn Fn() -> bool,
        wait_until: Instant,
        immediate: bool,
    ) -> Result<WakeClaimPoll> {
        let recipient = recipient(launch)?;
        let workspace = self.channel_caller_workspace(launch)?;
        let service = &self.inner.agents;
        let (batch_id, generation) = {
            let Some(_writer) = service.try_callback_guard()? else {
                return Ok(WakeClaimPoll::Deferred);
            };
            self.with_current_agent_receiver(launch, &receiver.id, |_| ())?;
            let mut state = service.state.lock().unwrap();
            let (pending, active, _) = ChannelLane::availability(&state, launch);
            if !pending || active || RoleLane::availability(&state, launch).1 {
                return Ok(WakeClaimPoll::Empty);
            }
            let lane = state
                .channel_lanes
                .get_mut(recipient.launch)
                .expect("pending channel work");
            let generation = lane
                .last_generation
                .checked_add(1)
                .context("notification generation exhausted")?;
            let batch_id = format!("{BATCH_PREFIX}{}", Uuid::new_v4());
            lane.last_generation = generation;
            lane.active = Some(ChannelDispatch {
                batch_id: batch_id.clone(),
                deadline: None,
                generation,
            });
            (batch_id, generation)
        };
        let claimed = self.inner.channels.with_wake_claim_store(
            wait_until,
            immediate,
            &|| !connected() || self.session_end_requested(),
            &|workspace| self.delivery_workspace_open(workspace),
            |store| {
                let deadline = wake_deadline(now());
                let claim = ChannelClaim {
                    recipient,
                    batch_id: &batch_id,
                    receiver_id: &receiver.id,
                    generation,
                    deadline,
                };
                let wake = store.claim_wakes(
                    &claim,
                    Some(&workspace),
                    &|workspace| {
                        self.with_current_agent_receiver(launch, &receiver.id, |_| ())?;
                        self.channel_authority(workspace, Some(launch), false, connected)
                    },
                    || {
                        ensure!(connected(), "subscription transport disconnected");
                        self.admit_channel_receiver(launch, peer, &receiver.id)
                    },
                )?;
                let mut state = service.state.lock().unwrap();
                if let Some(lane) = state.channel_lanes.get_mut(recipient.launch) {
                    if wake.is_none() && lane.pending_binding == Some(recipient.binding) {
                        // Publication and this empty probe both own the channel store.
                        lane.pending_binding = None;
                        lane.revision = lane.revision.wrapping_add(1);
                    }
                    if let Some(active) = &mut lane.active
                        && active.generation == generation
                    {
                        active.deadline = Some(deadline);
                    }
                }
                Ok(wake.map(|wake| (wake, deadline)))
            },
        );
        if !matches!(claimed, Ok(Some(Some(_)))) {
            service.release_channel_dispatch(recipient.launch, &batch_id, generation);
        }
        let (wake, deadline) = match claimed? {
            None => return Ok(WakeClaimPoll::Deferred),
            Some(None) => return Ok(WakeClaimPoll::Empty),
            Some(Some(delivery)) => delivery,
        };
        if now() >= deadline
            || !connected()
            || self.wake_receiver_live(launch, &receiver.id).is_err()
        {
            self.channel_subscription_disconnected(
                recipient.launch,
                &receiver.id,
                &wake.batch_id,
                generation,
            )?;
            bail!("channel subscriber changed before wake response");
        }
        Ok(WakeClaimPoll::Ready(json!({"notification": {
            "notification_id": wake.batch_id, "generation": generation,
            "session_id": receiver.session_id, "mode": receiver.mode,
            "message_count": wake.pending_count, "unread_count": wake.pending_count,
            "channel_wake": wake,
        }})))
    }

    fn admit_channel_receiver(&self, launch: &Launch, peer: &Peer, receiver: &str) -> Result<()> {
        self.agent_receiver_peer(launch, peer, receiver)?;
        self.wake_receiver_live(launch, receiver)
    }

    pub(super) fn channel_wake_current(
        &self,
        launch: &Launch,
        peer: &Peer,
        receiver_id: &str,
        batch_id: &str,
        generation: u64,
        connected: &dyn Fn() -> bool,
    ) -> Result<bool> {
        let recipient = recipient(launch)?;
        let workspace = self.channel_caller_workspace(launch)?;
        let current = self.inner.channels.with_wake_delivery_store(
            &|| !connected() || self.session_end_requested(),
            &|workspace| self.delivery_workspace_open(workspace),
            |store| {
                let claim = ChannelClaim {
                    recipient,
                    batch_id,
                    receiver_id,
                    generation,
                    deadline: 0,
                };
                let current =
                    store.channel_wake_current(&claim, now(), Some(&workspace), &|workspace| {
                        self.channel_authority(workspace, Some(launch), false, &|| true)
                    })?;
                #[cfg(test)]
                self.inner
                    .agents
                    .wait_channel_barrier(ChannelTestPause::Validate);
                self.admit_channel_receiver(launch, peer, receiver_id)?;
                Ok(current)
            },
        )?;
        if !current {
            self.inner.agents.release_channel_dispatch(
                &launch.grant.launch_id,
                batch_id,
                generation,
            );
        }
        Ok(current)
    }

    pub(super) fn channel_wake_outcome(
        &self,
        launch: &Launch,
        peer: &Peer,
        (receiver, batch, generation): (&str, &str, u64),
        outcome: AgentWakeOutcome,
        connected: &dyn Fn() -> bool,
    ) -> Result<Value> {
        let (outcome, reason) = safe_wake_outcome(launch, &outcome)?;
        let recorded = self.inner.channels.with_wake_delivery_store(
            &|| !connected() || self.session_end_requested(),
            &|workspace| self.delivery_workspace_open(workspace),
            |store| {
                self.admit_channel_receiver(launch, peer, receiver)?;
                store.settle_channel_wake(
                    &launch.grant.launch_id,
                    receiver,
                    batch,
                    generation,
                    outcome,
                    reason,
                    || self.wake_receiver_live(launch, receiver),
                )
            },
        )?;
        self.inner
            .agents
            .release_channel_dispatch(&launch.grant.launch_id, batch, generation);
        Ok(json!({"recorded": recorded}))
    }

    pub(super) fn channel_subscription_disconnected(
        &self,
        launch: &str,
        receiver: &str,
        batch: &str,
        generation: u64,
    ) -> Result<()> {
        let settled = self.inner.channels.with_wake_delivery_store(
            &|| self.session_end_requested(),
            &|workspace| self.delivery_workspace_open(workspace),
            |store| {
                store.settle_channel_wake(
                    launch,
                    receiver,
                    batch,
                    generation,
                    "unknown",
                    Some("subscription transport disconnected before native confirmation"),
                    || Ok(()),
                )
            },
        );
        if let Err(error) = settled {
            if error.is::<crate::channels::ChannelAdmission>() {
                // The claim already committed; cleanup pressure is not a pre-dispatch refusal.
                return Err(anyhow::anyhow!("{error:#}"));
            }
            return Err(error);
        }
        self.inner
            .agents
            .release_channel_dispatch(launch, batch, generation);
        Ok(())
    }
}

/// Keep the launch's own credential out of every string that others can read.
fn refuse_secret(launch: &Launch, content: &impl serde::Serialize, what: &str) -> Result<()> {
    ensure!(
        !serde_json::to_string(content)?.contains(&launch.grant.token),
        "{what} contains a private capability"
    );
    Ok(())
}

fn channel_tool_reply(payload: Payload) -> Result<Value> {
    let mut value = payload.into_json()?;
    if value["kind"] == "posted" {
        value["reply_target"] = json!({
            "channel_id": value["channel_id"],
            "reply_to": value["message"]["id"],
        });
    }
    Ok(value)
}
