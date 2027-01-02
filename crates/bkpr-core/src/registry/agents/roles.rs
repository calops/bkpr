use super::role_wakes::LaneWake;
use super::*;
use crate::registry::sessions::ClientLease;
use bkpr_protocol::channels::{ChannelId, ChannelMentionBinding, Participant, ParticipantId};
use bkpr_protocol::roles::{
    APPROVAL_TIMEOUT_MS, Approval as Prompt, JoinApproval, JoinWake, JoinWakeChange, RoleApproval,
    RoleEvent, RoleEventKind, RoleGrant, RoleGrantId, RoleOrigin, RoleRequest, RoleRequestId,
    RoleResponse, RoleWake, RoleWakeChange, WorkspaceRole,
};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

// Both bounds apply to role and join requests separately, so neither kind crowds the other.
const MAX_PENDING: usize = 64;
const MAX_RECEIPTS: usize = 256;
const MAX_OPEN_JOINS: usize = 4;
const ROLE_RETRY: Duration = Duration::from_millis(250);

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::registry) struct CoordinatorCheckpoint {
    pub(in crate::registry) session_id: String,
    pub(in crate::registry) assignments: BTreeMap<String, CoordinatorResume>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::registry) struct CoordinatorResume {
    pub(in crate::registry) pane_id: String,
    kind: HarnessKind,
    conversation_id: String,
    participant: ParticipantId,
    origin: RoleOrigin,
    #[serde(skip)]
    binding: Option<ChannelMentionBinding>,
}

impl CoordinatorResume {
    pub(in crate::registry) fn matches(
        &self,
        pane: &str,
        native: &HarnessRecovery,
        participant: &ParticipantId,
    ) -> bool {
        self.pane_id == pane
            && self.kind == native.kind
            && self.conversation_id == native.conversation_id
            && self.participant == *participant
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum RequestState {
    Pending,
    Approved,
    Denied,
    Expired,
    Retired,
    Superseded,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Subject {
    Role,
    Join(ChannelId),
}

impl Subject {
    fn same_kind(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

/// Requesting launch and what it asked for.
type RequestKey = (String, Subject);

struct Pending {
    prompt: Prompt,
    deadline: Instant,
    state: RequestState,
    deciding: bool,
}

impl Pending {
    fn receipt(&self) -> Value {
        self.receipt_as(self.state)
    }

    fn receipt_as(&self, state: RequestState) -> Value {
        let mut receipt = json!({"request_id": self.prompt.id(), "state": state, "expires_at_ms": self.prompt.expires_at_ms()});
        if let Prompt::Join(prompt) = &self.prompt {
            receipt["channel_id"] = json!(prompt.channel_id);
        }
        receipt
    }

    fn advance_decision_generation(&mut self) {
        let generation = match &mut self.prompt {
            Prompt::Role(prompt) => &mut prompt.decision_generation,
            Prompt::Join(prompt) => &mut prompt.decision_generation,
        };
        *generation = generation
            .checked_add(1)
            .expect("role decision generation exhausted");
    }

    /// Undecided and within its deadline, or reserved by a decision in progress.
    fn is_open(&self, clock: Instant) -> bool {
        self.state == RequestState::Pending && (self.deciding || clock < self.deadline)
    }

    /// Without an answer, and not yet expired at `clock`.
    fn unanswered_at(&self, clock: Instant) -> bool {
        clock < self.deadline
            && match self.state {
                RequestState::Pending => !self.deciding,
                RequestState::Expired => true,
                _ => false,
            }
    }

    /// A refusal that still answers repeated join requests from the same binding.
    fn is_refusal(&self) -> bool {
        self.state == RequestState::Denied && matches!(self.prompt, Prompt::Join(_))
    }
}

/// The prompt a user answers, exactly as their attachment displayed it.
struct Answer<'a> {
    request_id: &'a RoleRequestId,
    decision_generation: u64,
    requester: &'a ChannelMentionBinding,
    approve: bool,
}

#[derive(Default)]
struct Approvals {
    // One latest receipt per launch and subject. Terminal receipts cannot be decided again.
    requests: BTreeMap<RequestKey, Pending>,
    activity: BTreeMap<String, u64>,
    activity_order: u64,
    recipient: Option<String>,
}

impl Approvals {
    fn expire(&mut self, now: Instant) -> bool {
        let mut changed = false;
        for request in self.requests.values_mut() {
            if request.state == RequestState::Pending
                && !request.deciding
                && now >= request.deadline
            {
                request.state = RequestState::Expired;
                changed = true;
            }
        }
        changed
    }

    fn deadline(&self) -> Option<Instant> {
        self.requests
            .values()
            .filter(|r| r.state == RequestState::Pending && !r.deciding)
            .map(|r| r.deadline)
            .min()
    }

    fn set_recipient(&mut self, recipient: Option<String>) -> bool {
        if self.recipient == recipient {
            return false;
        }
        self.recipient = recipient;
        let mut visible_changed = false;
        for pending in self
            .requests
            .values_mut()
            .filter(|r| r.state == RequestState::Pending)
        {
            pending.advance_decision_generation();
            visible_changed |= !pending.deciding;
        }
        visible_changed
    }

    fn prior_holder_changed(&mut self, workspace: &str, current: Option<&RoleGrant>) {
        for pending in self
            .requests
            .values_mut()
            .filter(|r| r.state == RequestState::Pending)
        {
            let Prompt::Role(prompt) = &mut pending.prompt else {
                continue;
            };
            if prompt.workspace_id != workspace
                || prompt.prior_holder.as_ref().map(|g| &g.id) == current.map(|g| &g.id)
            {
                continue;
            }
            if current.is_some_and(|grant| grant.holder.launch_id == prompt.requester.launch_id) {
                pending.state = RequestState::Approved;
            } else {
                prompt.prior_holder = current.cloned();
            }
            pending.advance_decision_generation();
        }
    }

    /// Drop the oldest spent receipt of this kind if a new key would pass its bound.
    /// False if every receipt still has to answer for its request.
    #[must_use]
    fn make_room(&mut self, key: &RequestKey, clock: Instant) -> bool {
        let same_kind = |other: &RequestKey| other.1.same_kind(&key.1);
        if self.requests.contains_key(key)
            || self.requests.keys().filter(|key| same_kind(key)).count() < MAX_RECEIPTS
        {
            return true;
        }
        let spent = self
            .requests
            .iter()
            .filter(|(key, r)| same_kind(key) && !r.is_open(clock) && !r.is_refusal())
            .min_by_key(|(_, r)| r.deadline)
            .map(|(key, _)| key.clone());
        spent.is_some_and(|spent| self.requests.remove(&spent).is_some())
    }
}

#[derive(Default)]
pub(in crate::registry) struct RoleService {
    approvals: Mutex<Approvals>,
    revision: AtomicU64,
    grants_present: AtomicBool,
    check_retired: AtomicBool,
    wake: std::sync::OnceLock<crossbeam_channel::Sender<()>>,
    restore_not_before: Mutex<Option<Instant>>,
    #[cfg(test)]
    prepare_barrier: Mutex<Option<Arc<SpawnBarrier>>>,
    #[cfg(test)]
    restore_busy: Mutex<Option<std::sync::mpsc::SyncSender<&'static str>>>,
}

impl RoleService {
    pub(in crate::registry) fn start(&self, registry: &Registry) -> Result<()> {
        let (wake, events) = crossbeam_channel::bounded(1);
        let inner = Arc::downgrade(&registry.inner);
        std::thread::Builder::new()
            .name("bkpr-role-deadlines".into())
            .spawn(move || {
                let mut deadline = None;
                loop {
                    let result = if let Some(deadline) = deadline {
                        events.recv_deadline(deadline)
                    } else {
                        events
                            .recv()
                            .map_err(|_| crossbeam_channel::RecvTimeoutError::Disconnected)
                    };
                    if result == Err(crossbeam_channel::RecvTimeoutError::Disconnected) {
                        break;
                    }
                    let Some(inner) = inner.upgrade() else {
                        break;
                    };
                    let registry = Registry {
                        inner,
                        fresh: false,
                        lifecycle_owner: false,
                    };
                    if registry.role_service_closed() {
                        break;
                    }
                    deadline = registry.maintain_roles_at(Instant::now());
                }
            })?;
        let _ = self.wake.set(wake);
        Ok(())
    }

    #[cfg(test)]
    pub(in crate::registry) fn pause_prepare(&self, barrier: Arc<SpawnBarrier>) {
        *self.prepare_barrier.lock().unwrap() = Some(barrier);
    }

    #[cfg(test)]
    pub(in crate::registry) fn notify_restore_busy(
        &self,
        seen: std::sync::mpsc::SyncSender<&'static str>,
    ) {
        *self.restore_busy.lock().unwrap() = Some(seen);
    }

    #[cfg(test)]
    fn wait_prepare_barrier(&self) {
        let barrier = self.prepare_barrier.lock().unwrap().take();
        if let Some(barrier) = barrier {
            let _ = barrier.entered.send(());
            let _ = barrier.resume.lock().unwrap().recv();
        }
    }

    fn signal(&self) {
        if let Some(wake) = self.wake.get() {
            let _ = wake.try_send(());
        }
    }
}

impl Registry {
    pub(in crate::registry) fn checkpoint_coordinators(
        &self,
    ) -> Result<Option<CoordinatorCheckpoint>> {
        // New decisions must fail their binding fence, but those that already
        // hold the writer can still commit. Take their resulting snapshot.
        {
            let _transaction = self.inner.transaction.lock().unwrap();
            let mut state = self.inner.state.lock().unwrap();
            healthy(&state)?;
            if self.session_end_requested() {
                return Ok(None);
            }
            state.closing = true;
            self.inner.changed.notify_all();
        }
        self.inner.channels.invalidate();
        self.inner.channels.with_stopping_store(|store| {
            let Some(store) = store else { return Ok(None) };
            let _transaction = self.inner.transaction.lock().unwrap();
            let state = self.inner.state.lock().unwrap();
            healthy(&state)?;
            let agents = self.inner.agents.state.lock().unwrap();
            let captures = self.inner.captures.lock().unwrap();
            let assignments: BTreeMap<_, _> = store
                .role_grants()
                .filter_map(|grant| {
                    let workspace = &grant.workspace_id;
                    let (pane, current, _, _) =
                        exact_role_target(&state, &agents, &captures, workspace, &grant.holder)
                            .ok()?;
                    let native = current.managed.conversation.as_ref()?;
                    let descriptor = state.record.automatic.get(&pane.id)?;
                    let saved = state.record.channel_participants.get(&pane.id)?;
                    if descriptor.kind != current.grant.kind
                        || descriptor.conversation_id != native.id
                        || saved.workspace_id != *workspace
                        || saved.id != grant.holder.participant_id
                    {
                        return None;
                    }
                    Some((
                        workspace.clone(),
                        CoordinatorResume {
                            pane_id: pane.id.clone(),
                            kind: descriptor.kind,
                            conversation_id: native.id.clone(),
                            participant: saved.id.clone(),
                            origin: grant.origin,
                            binding: None,
                        },
                    ))
                })
                .collect();
            Ok((!assignments.is_empty()).then(|| CoordinatorCheckpoint {
                session_id: self.inner.session.session_id.clone(),
                assignments,
            }))
        })
    }

    pub(in crate::registry) fn queue_coordinator_restore(
        &self,
        workspace: &str,
        target: ChannelMentionBinding,
    ) {
        if let Some(saved) = self
            .inner
            .state
            .lock()
            .unwrap()
            .pending_coordinators
            .get_mut(workspace)
        {
            saved.binding = Some(target);
            self.inner.roles.signal();
        }
    }

    fn role_service_closed(&self) -> bool {
        self.session_end_requested() || self.inner.state.lock().unwrap().closing
    }

    fn restore_coordinator(&self) -> Option<Instant> {
        let roles = &self.inner.roles;
        {
            let mut retry_at = roles.restore_not_before.lock().unwrap();
            if let Some(not_before) = *retry_at
                && Instant::now() < not_before
            {
                return Some(not_before);
            }
            *retry_at = None;
        }
        let (workspace, target) = self
            .inner
            .state
            .lock()
            .unwrap()
            .pending_coordinators
            .iter()
            .find_map(|(workspace, saved)| {
                saved
                    .binding
                    .clone()
                    .map(|target| (workspace.clone(), target))
            })?;
        let restored = self.inner.channels.try_channel_store(
            &|| self.role_service_closed(),
            |store| -> Result<()> {
                let saved = self
                    .inner
                    .state
                    .lock()
                    .unwrap()
                    .pending_coordinators
                    .remove(&workspace);
                let Some(saved) = saved.filter(|saved| saved.binding.as_ref() == Some(&target))
                else {
                    return Ok(());
                };
                if store.role_grant(&workspace).is_some() {
                    return Ok(());
                }
                let Ok(binding) =
                    self.fence_user_mentions(&workspace, std::slice::from_ref(&target))
                else {
                    return Ok(());
                };
                let Ok((participant, _)) = self.resolve_role_target(&workspace, &target) else {
                    return Ok(());
                };
                let grant = new_grant(
                    workspace.clone(),
                    WorkspaceRole::Coordinator,
                    target.clone(),
                    participant.display_name,
                    saved.origin,
                );
                let former = store.set_role(grant.clone())?;
                self.inner
                    .roles
                    .grants_present
                    .store(true, Ordering::Release);
                drop(binding);
                self.role_grant_changed(&workspace, former, Some(&grant));
                Ok(())
            },
        );
        if let Err(error) = &restored
            && let Some(_admission) = error.downcast_ref::<crate::channels::ChannelAdmission>()
            && self.channel_binding_live(&target.launch_id, target.binding_generation)
        {
            let retry_at = Instant::now() + ROLE_RETRY;
            *roles.restore_not_before.lock().unwrap() = Some(retry_at);
            #[cfg(test)]
            if let Some(seen) = roles.restore_busy.lock().unwrap().take() {
                let _ = seen.try_send(_admission.target_id());
            }
            return Some(retry_at);
        }
        match restored {
            Ok(Some(Ok(()))) => {}
            Ok(Some(Err(error))) => eprintln!("bkprd: could not restore Coordinator: {error:#}"),
            unavailable => {
                self.inner
                    .state
                    .lock()
                    .unwrap()
                    .pending_coordinators
                    .remove(&workspace);
                if let Err(error) = unavailable
                    && !error.is::<crate::channels::ChannelAdmission>()
                {
                    eprintln!("bkprd: could not restore Coordinator: {error:#}");
                }
            }
        }
        // At most one tenure commit per turn, even when many workspaces bind together.
        roles.signal();
        None
    }

    pub(in crate::registry) fn role_roster_changed(&self) {
        self.publish_role_event(RoleEventKind::Roster, None);
    }

    pub(in crate::registry) fn role_launches_changed(&self) {
        self.role_roster_changed();
        let roles = &self.inner.roles;
        roles.check_retired.store(true, Ordering::Release);
        roles.signal();
    }

    fn publish_role_event(&self, kind: RoleEventKind, only: Option<&str>) {
        let clients = self.inner.clients.lock().unwrap();
        let selected: Vec<_> = if let Some(id) = only {
            clients
                .get(id)
                .filter(|client| client.role_events())
                .cloned()
                .into_iter()
                .collect()
        } else {
            clients
                .values()
                .filter(|client| client.role_events())
                .cloned()
                .collect()
        };
        drop(clients);
        if selected.is_empty() {
            return;
        }
        let revision = self.inner.roles.revision.fetch_add(1, Ordering::AcqRel) + 1;
        let event = ClientEvent::roles_changed(RoleEvent { revision, kind });
        let mut codec = bkpr_protocol::wire::Codec::new();
        if let Ok(frame) = codec.encode_client_event(&event).and_then(|payload| {
            bkpr_protocol::wire::encode_frame(bkpr_protocol::wire::Kind::ClientEvent, payload)
        }) {
            for client in selected {
                client.send_role_event(&frame);
            }
        }
    }

    fn publish_approval_event(&self, recipient: Option<&str>) {
        if let Some(id) = recipient {
            self.publish_role_event(RoleEventKind::Approvals, Some(id));
        }
    }

    fn approvals_changed(&self) {
        let recipient = self.inner.roles.approvals.lock().unwrap().recipient.clone();
        self.publish_approval_event(recipient.as_deref());
        self.inner.roles.signal();
    }

    fn select_role_recipient(&self, approvals: &mut Approvals) -> bool {
        let recipient = {
            let clients = self.inner.clients.lock().unwrap();
            approvals
                .activity
                .iter()
                .filter(|(id, _)| {
                    clients
                        .get(id.as_str())
                        .is_some_and(|client| client.role_connected())
                })
                .max_by_key(|(_, order)| *order)
                .map(|(id, _)| id.clone())
        };
        approvals.set_recipient(recipient)
    }

    pub(in crate::registry) fn role_client_detached(&self, id: &str) {
        let mut approvals = self.inner.roles.approvals.lock().unwrap();
        approvals.activity.remove(id);
        if approvals.recipient.as_deref() != Some(id) {
            return;
        }
        let changed = self.select_role_recipient(&mut approvals);
        let recipient = approvals.recipient.clone();
        drop(approvals);
        if changed {
            self.publish_approval_event(recipient.as_deref());
        }
    }

    fn role_activity(
        &self,
        client: &ClientLease,
        eligible: bool,
        connected: &dyn Fn() -> bool,
    ) -> Result<RoleResponse> {
        let mut approvals = self.inner.roles.approvals.lock().unwrap();
        ensure!(connected(), "role attachment disconnected");
        client.enable_role_events();
        let was_selected = approvals.recipient.as_deref() == Some(&client.id);
        if eligible {
            approvals.activity_order += 1;
            let order = approvals.activity_order;
            if let Some(current) = approvals.activity.get_mut(&client.id) {
                *current = order;
            } else {
                approvals.activity.insert(client.id.clone(), order);
            }
            if !was_selected {
                let before = approvals.recipient.clone();
                let changed = approvals.set_recipient(Some(client.id.clone()));
                drop(approvals);
                if changed {
                    self.publish_approval_event(before.as_deref());
                    self.publish_approval_event(Some(&client.id));
                }
            }
        } else {
            approvals.activity.remove(&client.id);
            if was_selected {
                let changed = self.select_role_recipient(&mut approvals);
                let after = approvals.recipient.clone();
                drop(approvals);
                if changed {
                    self.publish_approval_event(Some(&client.id));
                    self.publish_approval_event(after.as_deref());
                }
            }
        }
        Ok(RoleResponse::Activity {})
    }

    pub(in crate::registry) fn request_roles(
        &self,
        client: &ClientLease,
        request: RoleRequest,
        connected: &dyn Fn() -> bool,
    ) -> Result<Payload> {
        request.validate()?;
        if let RoleRequest::Activity { eligible } = request {
            return self
                .role_activity(client, eligible, connected)
                .map(Payload::Roles);
        }
        let roles = &self.inner.roles;
        let response = self.inner.channels.with_channel_store(
            &|| !connected() || self.session_end_requested(),
            |store| {
                ensure!(connected(), "role attachment disconnected");
                match request {
                    RoleRequest::Snapshot {} => {
                        let revision = roles.revision.load(Ordering::Acquire);
                        let approvals = roles.approvals.lock().unwrap();
                        let selected = approvals.recipient.as_deref() == Some(&client.id);
                        let now = Instant::now();
                        let (mut role_prompts, mut join_prompts) = (Vec::new(), Vec::new());
                        for pending in approvals.requests.values().filter(|r| {
                            selected
                                && r.state == RequestState::Pending
                                && !r.deciding
                                && now < r.deadline
                        }) {
                            match &pending.prompt {
                                Prompt::Role(prompt) => role_prompts.push(prompt.clone()),
                                Prompt::Join(prompt) => join_prompts.push(prompt.clone()),
                            }
                        }
                        drop(approvals);
                        Ok(RoleResponse::Snapshot {
                            revision,
                            grants: self.role_grants_by_liveness(
                                store.role_grants(),
                                true,
                                RoleGrant::clone,
                            ),
                            approvals: role_prompts,
                            join_approvals: join_prompts,
                        })
                    }
                    RoleRequest::Set {
                        workspace_id,
                        role,
                        target,
                    } => {
                        let _binding =
                            self.fence_user_mentions(&workspace_id, target.as_slice())?;
                        self.require_role_client(client, connected)?;
                        let grant = if let Some(target) = target {
                            if let Some(grant) = store
                                .role_grant(&workspace_id)
                                .filter(|grant| grant.holder.launch_id == target.launch_id)
                            {
                                self.inner
                                    .state
                                    .lock()
                                    .unwrap()
                                    .pending_coordinators
                                    .remove(&workspace_id);
                                return Ok(RoleResponse::Updated {
                                    grant: Some(grant.clone()),
                                });
                            }
                            let (participant, _) =
                                self.resolve_role_target(&workspace_id, &target)?;
                            let grant = new_grant(
                                workspace_id.clone(),
                                role,
                                target,
                                participant.display_name,
                                RoleOrigin::Command,
                            );
                            let former = store.set_role(grant.clone())?;
                            self.role_grant_changed(&workspace_id, former, Some(&grant));
                            roles.grants_present.store(true, Ordering::Release);
                            Some(grant)
                        } else {
                            let former = store.remove_role(&workspace_id);
                            if former.is_some() {
                                self.role_grant_changed(&workspace_id, former, None);
                            }
                            None
                        };
                        self.inner
                            .state
                            .lock()
                            .unwrap()
                            .pending_coordinators
                            .remove(&workspace_id);
                        roles
                            .grants_present
                            .store(store.role_grants().next().is_some(), Ordering::Release);
                        Ok(RoleResponse::Updated { grant })
                    }
                    RoleRequest::Decide {
                        request_id,
                        decision_generation,
                        requester,
                        expected_holder,
                        approve,
                    } => {
                        let key = (requester.launch_id.clone(), Subject::Role);
                        let workspace = self.decision_workspace(&key, &request_id)?;
                        let binding =
                            self.fence_user_mentions(&workspace, std::slice::from_ref(&requester))?;
                        let prior = store
                            .role_grant(&workspace)
                            .filter(|g| self.role_holder_alive(g))
                            .cloned();
                        let expected = expected_holder.as_ref();
                        let answer = Answer {
                            request_id: &request_id,
                            decision_generation,
                            requester: &requester,
                            approve,
                        };
                        let prompt =
                            self.begin_decision(client, connected, &key, &answer, |prompt| {
                                prior.as_ref().map(|g| &g.id) == expected
                                    && matches!(prompt, Prompt::Role(prompt)
                                        if prompt.prior_holder.as_ref().map(|g| &g.id) == expected)
                            })?;
                        let Prompt::Role(prompt) = prompt else {
                            unreachable!("a role subject holds a role prompt")
                        };
                        if !approve {
                            drop(binding);
                            self.approvals_changed();
                            return Ok(RoleResponse::Updated { grant: prior });
                        }
                        let grant = new_grant(
                            workspace.clone(),
                            prompt.role,
                            requester,
                            prompt.participant.display_name,
                            RoleOrigin::Approval,
                        );
                        #[cfg(test)]
                        roles.wait_prepare_barrier();
                        let prepared = store.set_role(grant.clone());
                        self.finish_decision(&key, prepared.is_ok());
                        let former = prepared?;
                        self.inner
                            .state
                            .lock()
                            .unwrap()
                            .pending_coordinators
                            .remove(&workspace);
                        roles.grants_present.store(true, Ordering::Release);
                        drop(binding);
                        self.role_grant_changed(&workspace, former, Some(&grant));
                        Ok(RoleResponse::Updated { grant: Some(grant) })
                    }
                    RoleRequest::DecideJoin {
                        request_id,
                        decision_generation,
                        requester,
                        channel_id,
                        approve,
                    } => {
                        let key = (
                            requester.launch_id.clone(),
                            Subject::Join(channel_id.clone()),
                        );
                        let workspace = self.decision_workspace(&key, &request_id)?;
                        let binding =
                            self.fence_user_mentions(&workspace, std::slice::from_ref(&requester))?;
                        let participant = &requester.participant_id;
                        let approve = approve || store.explicit_member(&channel_id, participant)?;
                        let answer = Answer {
                            request_id: &request_id,
                            decision_generation,
                            requester: &requester,
                            approve,
                        };
                        self.begin_decision(client, connected, &key, &answer, |_| true)?;
                        let (added, change) = if approve {
                            let added = store.join(&channel_id, &workspace, participant);
                            self.finish_decision(&key, added.is_ok());
                            (added?, JoinWakeChange::Joined)
                        } else {
                            (false, JoinWakeChange::Refused)
                        };
                        self.queue_join_wake(&requester.launch_id, workspace, channel_id, change);
                        drop(binding);
                        if added {
                            self.inner.channels.invalidate();
                            self.role_roster_changed();
                        }
                        self.approvals_changed();
                        Ok(RoleResponse::Updated { grant: None })
                    }
                    RoleRequest::Activity { .. } => unreachable!(),
                }
            },
        )?;
        Ok(Payload::Roles(response))
    }

    /// Workspace of the pending request being answered.
    fn decision_workspace(&self, key: &RequestKey, id: &RoleRequestId) -> Result<String> {
        self.inner
            .roles
            .approvals
            .lock()
            .unwrap()
            .requests
            .get(key)
            .filter(|r| r.prompt.id() == id)
            .map(|r| r.prompt.workspace_id().to_owned())
            .context("the request is no longer pending")
    }

    /// Check an answer against the exact prompt its attachment was shown, then deny the
    /// request or reserve it for the commit.
    fn begin_decision(
        &self,
        client: &ClientLease,
        connected: &dyn Fn() -> bool,
        key: &RequestKey,
        answer: &Answer<'_>,
        current: impl FnOnce(&Prompt) -> bool,
    ) -> Result<Prompt> {
        let mut approvals = self.inner.roles.approvals.lock().unwrap();
        ensure!(
            connected() && approvals.recipient.as_deref() == Some(&client.id),
            "the request is assigned to another attachment"
        );
        let pending = approvals
            .requests
            .get_mut(key)
            .context("the request is no longer pending")?;
        ensure!(
            pending.state == RequestState::Pending
                && !pending.deciding
                && Instant::now() < pending.deadline
                && pending.prompt.id() == answer.request_id
                && pending.prompt.decision_generation() == answer.decision_generation
                && pending.prompt.requester() == answer.requester
                && current(&pending.prompt),
            "the request changed or expired; refresh before deciding"
        );
        if answer.approve {
            pending.deciding = true;
        } else {
            pending.state = RequestState::Denied;
        }
        Ok(pending.prompt.clone())
    }

    /// Settle a reserved decision. A failed commit returns the prompt to its recipient.
    fn finish_decision(&self, key: &RequestKey, committed: bool) {
        let roles = &self.inner.roles;
        {
            let mut approvals = roles.approvals.lock().unwrap();
            let pending = approvals.requests.get_mut(key).expect("reserved decision");
            pending.deciding = false;
            if committed {
                pending.state = RequestState::Approved;
                return;
            }
        }
        // Maintenance skipped the reserved request, so its launch may have exited meanwhile.
        roles.check_retired.store(true, Ordering::Release);
        self.approvals_changed();
    }

    /// Settle the join requests for `channel` whose sessions a membership change let in. The
    /// change arrived at `sent`; a request that expired since then still gets its answer.
    /// Runs under the channel writer that committed it, so no other change can intervene.
    pub(in crate::registry) fn settle_admitted_joins(
        &self,
        store: &crate::channels::Store,
        channel: &ChannelId,
        sent: Instant,
    ) {
        let approvals = &self.inner.roles.approvals;
        let subject = Subject::Join(channel.clone());
        let waiting: Vec<_> = approvals
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|(key, r)| key.1 == subject && r.unanswered_at(sent))
            .map(|(key, r)| {
                let prompt = &r.prompt;
                (
                    key.clone(),
                    prompt.workspace_id().to_owned(),
                    prompt.requester().clone(),
                )
            })
            .collect();
        let mut settled = false;
        for (key, workspace, target) in waiting {
            if !store
                .is_member(channel, &target.participant_id)
                .unwrap_or(false)
            {
                continue;
            }
            let Ok(_binding) = self.fence_user_mentions(&workspace, std::slice::from_ref(&target))
            else {
                continue;
            };
            approvals
                .lock()
                .unwrap()
                .requests
                .get_mut(&key)
                .expect("the channel writer admits join requests")
                .state = RequestState::Approved;
            self.queue_join_wake(
                &target.launch_id,
                workspace,
                channel.clone(),
                JoinWakeChange::Joined,
            );
            settled = true;
        }
        if settled {
            self.approvals_changed();
        }
    }

    fn require_role_client(
        &self,
        client: &ClientLease,
        connected: &dyn Fn() -> bool,
    ) -> Result<()> {
        let approvals = self.inner.roles.approvals.lock().unwrap();
        ensure!(
            connected() && approvals.activity.contains_key(&client.id),
            "role command requires an eligible input attachment"
        );
        Ok(())
    }

    fn resolve_role_target(
        &self,
        workspace: &str,
        target: &ChannelMentionBinding,
    ) -> Result<(Participant, String)> {
        let state = self.inner.state.lock().unwrap();
        let agents = self.inner.agents.state.lock().unwrap();
        let captures = self.inner.captures.lock().unwrap();
        let (pane, launch, agent, workspace) =
            exact_role_target(&state, &agents, &captures, workspace, target)?;
        Ok((
            channel_agent(launch, agent, &state, pane),
            workspace.name.clone(),
        ))
    }

    fn role_workspace_open(&self, id: &str) -> bool {
        workspace_exists(&self.inner.state.lock().unwrap(), id)
    }

    fn role_holder_alive(&self, grant: &RoleGrant) -> bool {
        self.role_workspace_open(&grant.workspace_id)
            && self.role_launch_alive(&grant.holder.launch_id)
    }

    fn role_grants_by_liveness<'a, T>(
        &self,
        mut grants: impl Iterator<Item = &'a RoleGrant>,
        alive: bool,
        project: impl FnMut(&'a RoleGrant) -> T,
    ) -> Vec<T> {
        let Some(first) = grants.next() else {
            return Vec::new();
        };
        let state = self.inner.state.lock().unwrap();
        let workspaces: HashSet<_> = state
            .record
            .registry
            .workspaces
            .iter()
            .map(|workspace| workspace.id.as_str())
            .collect();
        let agents = self.inner.agents.state.lock().unwrap();
        let captures = self.inner.captures.lock().unwrap();
        std::iter::once(first)
            .chain(grants)
            .filter(|grant| {
                let id = &grant.holder.launch_id;
                let live = workspaces.contains(grant.workspace_id.as_str())
                    && agents.agents.contains_key(id)
                    && captures
                        .launches
                        .get(id)
                        .is_some_and(Launch::channel_launch_alive);
                live == alive
            })
            .map(project)
            .collect()
    }

    fn role_launch_alive(&self, id: &str) -> bool {
        let agents = self.inner.agents.state.lock().unwrap();
        agents.agents.contains_key(id)
            && self
                .inner
                .captures
                .lock()
                .unwrap()
                .launches
                .get(id)
                .is_some_and(Launch::channel_launch_alive)
    }

    fn agent_role_target(
        &self,
        launch: &Launch,
    ) -> Result<(String, ChannelMentionBinding, Participant, String)> {
        self.authorize_agent_guard(launch)?;
        let workspace = self.channel_caller_workspace(launch)?;
        let target = ChannelMentionBinding {
            participant_id: launch
                .channel_participant
                .clone()
                .context("no live channel participant")?,
            launch_id: launch.grant.launch_id.clone(),
            binding_generation: launch.binding_generation,
        };
        let (participant, name) = self.resolve_role_target(&workspace, &target)?;
        Ok((workspace, target, participant, name))
    }

    pub(super) fn agent_role_request(
        &self,
        launch: &Launch,
        role: WorkspaceRole,
        connected: &dyn Fn() -> bool,
    ) -> Result<Value> {
        self.inner.channels.with_channel_store(
            &|| !connected() || self.session_end_requested(),
            |store| {
                ensure!(
                    connected() && !self.session_end_requested(),
                    "role requester disconnected"
                );
                let (workspace, target, participant, workspace_name) =
                    self.agent_role_target(launch)?;
                let binding =
                    self.fence_user_mentions(&workspace, std::slice::from_ref(&target))?;
                let prior = store
                    .role_grant(&workspace)
                    .filter(|g| self.role_holder_alive(g));
                ensure!(
                    prior.is_none_or(|g| g.holder.launch_id != target.launch_id),
                    "launch already holds that role"
                );
                self.open_request(
                    launch,
                    connected,
                    binding,
                    Subject::Role,
                    &target,
                    |id, expires_at_ms| {
                        Prompt::Role(RoleApproval {
                            id,
                            decision_generation: 1,
                            workspace_id: workspace,
                            role,
                            requester: target.clone(),
                            participant,
                            prior_holder: prior.cloned(),
                            workspace_name,
                            expires_at_ms,
                        })
                    },
                )
            },
        )
    }

    pub(super) fn agent_channel_join(
        &self,
        launch: &Launch,
        channel_id: ChannelId,
        reason: Option<String>,
        connected: &dyn Fn() -> bool,
    ) -> Result<Value> {
        ensure!(
            reason
                .as_ref()
                .is_none_or(|reason| !reason.contains(&launch.grant.token)),
            "channel join reason contains a private capability"
        );
        self.inner.channels.with_channel_store(
            &|| !connected() || self.session_end_requested(),
            |store| {
                ensure!(
                    connected() && !self.session_end_requested(),
                    "role requester disconnected"
                );
                let (workspace, target, participant, workspace_name) =
                    self.agent_role_target(launch)?;
                let binding =
                    self.fence_user_mentions(&workspace, std::slice::from_ref(&target))?;
                let channel_name = store.joinable_name(&channel_id, &workspace)?;
                if store.explicit_member(&channel_id, &target.participant_id)? {
                    return Ok(json!({"state": "member", "channel_id": channel_id}));
                }
                self.open_request(
                    launch,
                    connected,
                    binding,
                    Subject::Join(channel_id.clone()),
                    &target,
                    |id, expires_at_ms| {
                        Prompt::Join(JoinApproval {
                            id,
                            decision_generation: 1,
                            workspace_id: workspace,
                            workspace_name,
                            channel_id,
                            channel_name,
                            requester: target.clone(),
                            participant,
                            reason,
                            expires_at_ms,
                        })
                    },
                )
            },
        )
    }

    /// Return this session's open request or standing refusal for `subject`, or open a new request.
    fn open_request(
        &self,
        launch: &Launch,
        connected: &dyn Fn() -> bool,
        binding: std::sync::MutexGuard<'_, ()>,
        subject: Subject,
        target: &ChannelMentionBinding,
        prompt: impl FnOnce(RoleRequestId, u64) -> Prompt,
    ) -> Result<Value> {
        let roles = &self.inner.roles;
        let mut approvals = roles.approvals.lock().unwrap();
        self.authorize_agent_guard(launch)?;
        ensure!(
            connected() && !self.session_end_requested(),
            "role requester disconnected"
        );
        let clock = Instant::now();
        let key = (target.launch_id.clone(), subject);
        if let Some(pending) = approvals.requests.get(&key)
            && pending.prompt.requester() == target
            && (pending.is_open(clock) || pending.is_refusal())
        {
            return Ok(pending.receipt());
        }
        let open = || {
            approvals
                .requests
                .iter()
                .filter(|(other, r)| other.1.same_kind(&key.1) && r.is_open(clock))
                .map(|(_, r)| r)
        };
        ensure!(
            key.1 == Subject::Role
                || open().filter(|r| r.prompt.requester() == target).count() < MAX_OPEN_JOINS,
            "this session already has {MAX_OPEN_JOINS} open join requests; wait for the user's answers"
        );
        ensure!(
            open().count() < MAX_PENDING,
            "too many open requests; try again later"
        );
        ensure!(
            approvals.make_room(&key, clock),
            "too many refused join requests are on record; try again after another session ends"
        );
        self.select_role_recipient(&mut approvals);
        let pending = Pending {
            prompt: prompt(
                RoleRequestId(Uuid::new_v4().to_string()),
                now().saturating_add(APPROVAL_TIMEOUT_MS),
            ),
            deadline: clock + Duration::from_millis(APPROVAL_TIMEOUT_MS),
            state: RequestState::Pending,
            deciding: false,
        };
        let receipt = pending.receipt();
        approvals.requests.insert(key, pending);
        let recipient = approvals.recipient.clone();
        drop(approvals);
        drop(binding);
        roles.signal();
        self.publish_approval_event(recipient.as_deref());
        Ok(receipt)
    }

    pub(super) fn agent_role_status(
        &self,
        launch: &Launch,
        role: WorkspaceRole,
        connected: &dyn Fn() -> bool,
    ) -> Result<Value> {
        self.inner.channels.with_channel_store(&|| !connected() || self.session_end_requested(), |store| {
            ensure!(connected(), "role requester disconnected");
            let (workspace, target, _, _) = self.agent_role_target(launch)?;
            let grant = store.role_grant(&workspace).filter(|g| g.holder.launch_id == target.launch_id);
            let approvals = self.inner.roles.approvals.lock().unwrap();
            let key = (target.launch_id.clone(), Subject::Role);
            let request = approvals.requests.get(&key).filter(|r| *r.prompt.requester() == target)
                .map(|r| if r.state == RequestState::Pending && !r.is_open(Instant::now()) {
                    r.receipt_as(RequestState::Expired)
                } else { r.receipt() });
            Ok(json!({"workspace_id": workspace, "role": role, "request": request, "grant": grant}))
        })
    }

    pub(super) fn agent_role_release(
        &self,
        launch: &Launch,
        role: WorkspaceRole,
        id: RoleGrantId,
        connected: &dyn Fn() -> bool,
    ) -> Result<Value> {
        self.inner.channels.with_channel_store(
            &|| !connected() || self.session_end_requested(),
            |store| {
                let (workspace, target, _, _) = self.agent_role_target(launch)?;
                let _binding =
                    self.fence_user_mentions(&workspace, std::slice::from_ref(&target))?;
                ensure!(connected(), "role requester disconnected");
                ensure!(
                    store
                        .role_grant(&workspace)
                        .is_some_and(|grant| grant.id == id
                            && grant.role == role
                            && grant.holder.launch_id == target.launch_id),
                    "role tenure is not current for this launch"
                );
                let former = store.remove_role(&workspace);
                self.inner
                    .roles
                    .grants_present
                    .store(store.role_grants().next().is_some(), Ordering::Release);
                self.role_grant_changed(&workspace, former, None);
                Ok(json!({"released": true}))
            },
        )
    }

    fn role_grant_changed(
        &self,
        workspace: &str,
        former: Option<RoleGrant>,
        active: Option<&RoleGrant>,
    ) {
        {
            let mut approvals = self.inner.roles.approvals.lock().unwrap();
            approvals.expire(Instant::now());
            approvals.prior_holder_changed(workspace, active);
        }
        if let Some(former) = former.as_ref() {
            self.queue_role_wake(former, RoleWakeChange::Revoked);
        }
        if let Some(active) = active {
            self.queue_role_wake(active, RoleWakeChange::Granted);
        }
        self.inner.channels.invalidate();
        self.role_roster_changed();
        self.approvals_changed();
    }

    pub(in crate::registry) fn maintain_roles_at(&self, clock: Instant) -> Option<Instant> {
        let roles = &self.inner.roles;
        let dirty = roles.check_retired.swap(false, Ordering::AcqRel);
        let (deadline, recipient, changed) =
            {
                let mut approvals = roles.approvals.lock().unwrap();
                let mut changed = approvals.expire(clock);
                if dirty {
                    for pending in approvals.requests.values_mut().filter(|r| {
                        r.state == RequestState::Pending && !r.deciding || r.is_refusal()
                    }) {
                        let target = pending.prompt.requester();
                        let state = if !self.role_launch_alive(&target.launch_id) {
                            RequestState::Retired
                        } else if !self
                            .channel_binding_live(&target.launch_id, target.binding_generation)
                        {
                            RequestState::Superseded
                        } else {
                            continue;
                        };
                        pending.state = state;
                        changed = true;
                    }
                }
                (approvals.deadline(), approvals.recipient.clone(), changed)
            };
        if changed {
            self.publish_approval_event(recipient.as_deref());
        }
        if dirty && roles.grants_present.load(Ordering::Acquire) {
            let result =
                self.inner
                    .channels
                    .with_channel_store(&|| self.session_end_requested(), |store| {
                        let retired =
                            self.role_grants_by_liveness(store.role_grants(), false, |g| {
                                g.workspace_id.clone()
                            });
                        for workspace in retired {
                            let former = store.remove_role(&workspace);
                            self.role_grant_changed(&workspace, former, None);
                        }
                        roles
                            .grants_present
                            .store(store.role_grants().next().is_some(), Ordering::Release);
                        Ok(())
                    });
            if result.is_err() {
                roles.check_retired.store(true, Ordering::Release);
                let retry = Instant::now() + ROLE_RETRY;
                return Some(deadline.map_or(retry, |deadline| deadline.min(retry)));
            }
        }
        match (deadline, self.restore_coordinator()) {
            (Some(approval), Some(restore)) => Some(approval.min(restore)),
            (approval, restore) => approval.or(restore),
        }
    }

    fn queue_role_wake(&self, grant: &RoleGrant, change: RoleWakeChange) {
        if !self.role_launch_alive(&grant.holder.launch_id) {
            return;
        }
        self.inner.agents.publish_role_wake(
            &grant.holder.launch_id,
            LaneWake::Role(RoleWake {
                workspace_id: grant.workspace_id.clone(),
                role: grant.role,
                grant_id: grant.id.clone(),
                change,
            }),
        );
    }

    /// Queue a join pointer. The caller holds the binding fence, which keeps the pointer
    /// from being queued behind a switch to another conversation.
    fn queue_join_wake(
        &self,
        launch_id: &str,
        workspace_id: String,
        channel_id: ChannelId,
        change: JoinWakeChange,
    ) {
        self.inner.agents.publish_role_wake(
            launch_id,
            LaneWake::Join(JoinWake {
                workspace_id,
                channel_id,
                change,
            }),
        );
    }
}

fn exact_role_target<'a>(
    state: &'a State,
    agents: &'a AgentState,
    captures: &'a crate::harness::Captures,
    workspace: &str,
    target: &ChannelMentionBinding,
) -> Result<(&'a PaneInfo, &'a Launch, &'a Agent, &'a Workspace)> {
    let owner = state
        .record
        .registry
        .workspaces
        .iter()
        .find(|entry| entry.id == workspace)
        .filter(|_| !state.closing_workspaces.contains(workspace))
        .context("role workspace unavailable")?;
    let launch = captures
        .launches
        .get(&target.launch_id)
        .context("role target is not live")?;
    let pane =
        channel_pane(state, &launch.grant.pane_id).context("role target pane is not live")?;
    let (current, agent) = live_channel_agent(
        state,
        pane,
        workspace,
        agents,
        captures,
        Some(&target.participant_id),
    )
    .filter(|(current, _)| {
        std::ptr::eq(*current, launch) && current.binding_generation == target.binding_generation
    })
    .context("role target binding changed")?;
    Ok((pane, current, agent, owner))
}

fn new_grant(
    workspace_id: String,
    role: WorkspaceRole,
    holder: ChannelMentionBinding,
    display_name: String,
    origin: RoleOrigin,
) -> RoleGrant {
    RoleGrant {
        id: RoleGrantId(Uuid::new_v4().to_string()),
        workspace_id,
        role,
        holder,
        display_name,
        origin,
        granted_at_ms: now(),
        channel_id: ChannelId(Uuid::new_v4().to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(key: &RequestKey, state: RequestState, deadline: Instant) -> Pending {
        let id = RoleRequestId(Uuid::new_v4().to_string());
        let requester = ChannelMentionBinding {
            participant_id: ParticipantId("agent".into()),
            launch_id: key.0.clone(),
            binding_generation: 1,
        };
        let participant = Participant {
            id: requester.participant_id.clone(),
            kind: bkpr_protocol::channels::ParticipantKind::Agent,
            display_name: "agent".into(),
        };
        let prompt = match &key.1 {
            Subject::Role => Prompt::Role(RoleApproval {
                id,
                decision_generation: 1,
                workspace_id: "workspace".into(),
                role: WorkspaceRole::Coordinator,
                requester,
                participant,
                prior_holder: None,
                workspace_name: "workspace".into(),
                expires_at_ms: 1,
            }),
            Subject::Join(channel_id) => Prompt::Join(JoinApproval {
                id,
                decision_generation: 1,
                workspace_id: "workspace".into(),
                workspace_name: "workspace".into(),
                channel_id: channel_id.clone(),
                channel_name: "private".into(),
                requester,
                participant,
                reason: None,
                expires_at_ms: 1,
            }),
        };
        Pending {
            prompt,
            deadline,
            state,
            deciding: false,
        }
    }

    #[test]
    fn join_receipts_do_not_evict_role_receipts() {
        let start = Instant::now();
        let clock = start + Duration::from_secs(MAX_RECEIPTS as u64 + 2);
        let join = |n: usize| {
            (
                format!("launch-{n}"),
                Subject::Join(ChannelId("private".into())),
            )
        };
        let role = ("launch-role".to_owned(), Subject::Role);
        let mut approvals = Approvals::default();
        approvals
            .requests
            .insert(role.clone(), receipt(&role, RequestState::Denied, start));
        for n in 0..MAX_RECEIPTS {
            let state = match n {
                0 => RequestState::Denied,
                _ => RequestState::Expired,
            };
            let deadline = start + Duration::from_secs(n as u64 + 1);
            approvals
                .requests
                .insert(join(n), receipt(&join(n), state, deadline));
        }

        assert!(approvals.make_room(&join(1), clock));
        assert_eq!(approvals.requests.len(), MAX_RECEIPTS + 1);
        assert!(approvals.make_room(&join(MAX_RECEIPTS), clock));
        assert_eq!(approvals.requests.len(), MAX_RECEIPTS);
        assert!(!approvals.requests.contains_key(&join(1)));
        assert!(approvals.requests.contains_key(&join(0)));
        assert!(approvals.requests.contains_key(&role));

        for request in approvals.requests.values_mut() {
            request.state = RequestState::Denied;
        }
        let refused = join(MAX_RECEIPTS);
        approvals.requests.insert(
            refused.clone(),
            receipt(&refused, RequestState::Denied, start),
        );
        let next = join(MAX_RECEIPTS + 1);
        assert!(!approvals.make_room(&next, clock));
        assert_eq!(approvals.requests.len(), MAX_RECEIPTS + 1);
        assert!(approvals.make_room(&refused, clock));
        assert!(approvals.make_room(&("launch-other".into(), Subject::Role), clock));

        approvals.requests.get_mut(&refused).unwrap().state = RequestState::Retired;
        assert!(approvals.make_room(&next, clock));
        assert!(!approvals.requests.contains_key(&refused));
    }
}
