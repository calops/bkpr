use super::usage::events::RowUpdate;
use super::*;
use crate::{
    harness::{self, Launch, Peer},
    harness_process::{self as proc, Process},
};
use std::{collections::HashMap, sync::atomic::Ordering, thread};
mod native_status;

fn observation_resolved(
    observation: &mut IntegrationObservation,
) -> (Option<String>, Option<bool>, bool) {
    if observation.pending
        && !observation.resolved
        && observation.started_at.elapsed() >= super::INTEGRATION_PROBE_TIMEOUT
    {
        observation.resolved = true;
    }
    (
        observation.launch_selector.clone(),
        observation.durable,
        observation.resolved,
    )
}

impl Registry {
    /// Resolves a launch credential and attaches its request-local binding guard.
    pub(super) fn lookup_agent_callback(
        &self,
        launch_id: &str,
        token: &str,
        guard: Option<AgentBindingGuard>,
    ) -> Result<Launch> {
        let mut launch = self
            .inner
            .captures
            .lock()
            .unwrap()
            .lookup(launch_id, token)?;
        launch.binding_guard = guard;
        Ok(launch)
    }

    /// Configure the private session socket and matching utility before any pane starts.
    pub fn configure_harnesses(&self, socket: &Path, executable: &Path) -> Result<()> {
        {
            let state = self.inner.state.lock().unwrap();
            ensure!(
                state.live.is_empty() && state.spawning == 0 && !state.closing,
                "configure harnesses before first pane"
            );
        }
        let environment = harness::provision(&self.inner.root, socket, executable)?;
        let _transaction = self.inner.transaction.lock().unwrap();
        let state = self.inner.state.lock().unwrap();
        ensure!(
            state.live.is_empty() && state.spawning == 0 && !state.closing,
            "pane started during harness configuration"
        );
        let mut configured = self.inner.spawn_environment.lock().unwrap();
        ensure!(
            configured.is_none(),
            "harness environment already configured"
        );
        *configured = Some(environment);
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn request_authenticated(&self, request: Request, peer: &Peer) -> Result<Payload> {
        self.request_authenticated_cancellable(request, peer, &|| true, Default::default())
    }
    pub(crate) fn request_authenticated_cancellable(
        &self,
        request: Request,
        peer: &Peer,
        is_connected: &dyn Fn() -> bool,
        support: wire::ReplySupport,
    ) -> Result<Payload> {
        ensure!(
            request.version == PROTOCOL_VERSION,
            "unsupported protocol version"
        );
        match request.operation {
            Operation::HarnessUsage { launch_id, token, report } => {
                let launch = self.inner.captures.lock().unwrap().lookup(&launch_id, &token)?;
                harness::validate_callback(peer, &launch)?;
                let lifetime = crate::control_lease::ProcessLifetime::observe(&launch.root)?;
                let observed_at_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?.as_millis().try_into()?;
                let prepared = super::usage::Service::prepare(bkpr_protocol::usage::UsageSource {
                    launch_id,
                    pane_id: launch.grant.pane_id.clone(),
                    harness: launch.grant.kind,
                    observed_at_ms,
                    live: true,
                    report,
                })?;
                let source = prepared.source();
                let workspace = self.inner.pane_workspace(&source.pane_id);
                let captures = self.inner.captures.lock().unwrap();
                captures.authorize(&launch)?;
                ensure!(lifetime.is_alive(), "usage reporting launch exited");
                let exited = captures.usage.take_exited();
                self.inner.usage_events.lock().unwrap().queue_exited(exited);
                let replaced = captures.usage.publish(prepared)?;
                let revision = captures.usage.revision();
                let update = RowUpdate::new(&revision, &source, replaced.source());
                // Taken before captures is released, so readings compare in this order.
                let mut events = self.inner.usage_events.lock().unwrap();
                drop(captures);
                events.observe(&source, workspace.as_deref());
                events.retire(true, &revision);
                events.queue_update(update);
                drop(events);
                self.inner.compare_usage_rows();
                drop((replaced, revision));
                let _ = self.inner.ci_wake.try_send(());
                Ok(json!({"accepted":true}))
            }
            Operation::Context {
                pane_id: Some(pane_id),
            } => self.pane_context(&pane_id),
            Operation::Context { pane_id: None } => self.context_for_peer(peer),
            Operation::PaneGuiLaunch { placement, argv, cwd } => {
                graphical::require_graphical_support(support.graphical_panes)?;
                #[cfg(target_os = "linux")]
                {
                    let mut result = self.launch_pane_gui(peer, placement, argv, cwd)?;
                    graphical::project_legacy_result(&mut result, support);
                    Ok(result)
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = (placement, argv, cwd);
                    bail!("managed Xvnc displays require a Linux host");
                }
            }
            Operation::Agent {
                launch_id,
                token,
                guard,
                request,
            } => {
                let launch = self.lookup_agent_callback(&launch_id, &token, guard)?;
                return self.agent_request(launch, peer, request, is_connected, support);
            }
            Operation::HarnessBegin { kind } => self.begin_capture(peer, kind, is_connected),
            Operation::HarnessEvent {
                launch_id,
                token,
                event,
            } => {
                ensure!(
                    !matches!(event, CaptureEvent::StatusReport { .. } | CaptureEvent::StatusEnroll { .. }),
                    "native status requires an enrolled stream"
                );
                let launch = self
                    .inner
                    .captures
                    .lock()
                    .unwrap()
                    .lookup(&launch_id, &token)?;
                let chain = harness::validate_callback(peer, &launch)?;
                if let CaptureEvent::Model { conversation, context_id, model } = event {
                    ensure!(context_id == conversation.id, "native model observation requires the root context");
                    let lifetime = crate::control_lease::ProcessLifetime::observe(&launch.root)?;
                    self.publish_model_observation(&launch, &lifetime, &conversation, model)?;
                    return Ok(Payload::Control(json!({"accepted":true})));
                }
                // Process/CWD observation stays outside every registry/agent writer.
                let descriptor = if let CaptureEvent::Bind {
                    conversation_id, ..
                } = &event
                {
                    let cwd = binding_cwd(&launch, &chain)?;
                    let descriptor = HarnessRecovery {
                        kind: launch.grant.kind,
                        conversation_id: conversation_id.clone(),
                        cwd,
                    };
                    recovery::validate(&descriptor)?;
                    Some(descriptor)
                } else {
                    None
                };
                let title_lifetime = descriptor
                    .as_ref()
                    .and_then(|_| {
                        launch.channel_lifetime.clone().or_else(|| {
                            crate::control_lease::ProcessLifetime::observe(&launch.root)
                                .ok()
                                .map(Arc::new)
                        })
                    });
                // Binding remains useful explicit recovery when foreground role
                // cannot be verified. Only proven activity grants automatic intent.
                let automatic_binding = descriptor.is_some()
                    && foreground_context(&launch).is_ok_and(|(active, _)| active);
                let notification_pane = self.capture_pane(&launch.grant.pane_id)?;
                let _notification_flush =
                    super::notification_capture::Flush::new(self, notification_pane);
                let _transaction = self.inner.transaction.lock().unwrap();
                {
                    let captures = self.inner.captures.lock().unwrap();
                    captures.authorize(&launch)?;
                    if matches!(
                        &event,
                        CaptureEvent::Bind { .. } | CaptureEvent::Unbind { .. }
                    ) {
                        let current = &captures.launches[&launch_id];
                        if !current.accepts_binding_event(&event)? {
                            // A known CAS miss must not revoke authority or publish
                            // a new pane revision.
                            return Ok(Payload::Control(json!({
                                "accepted":false,
                                "binding":current.binding_snapshot(),
                            })));
                        }
                    }
                }
                if matches!(&event, CaptureEvent::NativeContext { .. }) {
                    // Trusted native attestation is volatile and does not publish
                    // pane or status revisions per tool.
                    let _writer = self.inner.agents.callback_guard()?;
                    self.capture_pane(&launch.grant.pane_id)?;
                    self.inner
                        .captures
                        .lock()
                        .unwrap()
                        .event(&launch_id, &token, event)?;
                    return Ok(Payload::Control(json!({"accepted":true})));
                }
                let reports_binding = matches!(
                    &event,
                    CaptureEvent::Bind { .. } | CaptureEvent::Unbind { .. }
                );
                let mut coordinator = None;
                let binding_changed = if matches!(event, CaptureEvent::End) {
                    launch.control.revoke();
                    self.agent_retire(std::slice::from_ref(&launch_id));
                    let ended_intent = self.automatic_end(&launch);
                    self.inner
                        .captures
                        .lock()
                        .unwrap()
                        .event(&launch_id, &token, event)?;
                    let published = self.publish_capture_change(&launch);
                    self.inner.channels.reconcile_retired_work();
                    ended_intent?;
                    published?;
                    false
                } else {
                    self.inner.agents.check_health()?;
                    self.capture_pane(&launch.grant.pane_id)?;
                    if let Some(descriptor) = &descriptor {
                        let mut state = self.inner.state.lock().unwrap();
                        if state.resuming.get(&launch.grant.pane_id).is_some_and(|attempt| {
                            attempt.expected.kind != descriptor.kind
                                || attempt.expected.conversation_id != descriptor.conversation_id
                        }) {
                            state.discard_coordinator_resume(&launch.grant.pane_id);
                            bail!("native resume bound a different conversation");
                        }
                        ensure!(
                            !state
                                .resuming
                                .iter()
                                .any(|(id, attempt)| id != &launch.grant.pane_id
                                    && attempt.expected.kind == descriptor.kind
                                    && attempt.expected.conversation_id
                                        == descriptor.conversation_id),
                            "native conversation resume is reserved"
                        );
                    }
                    let binding_changed = self.agent_capture_event(&launch_id, &token, event)?;
                    let result = (|| -> Result<()> {
                        if let Some(descriptor) = descriptor {
                            coordinator = self.recovery_bind(
                                &launch,
                                descriptor,
                                automatic_binding,
                                title_lifetime,
                            )?;
                        }
                        self.publish_capture_change(&launch)
                    })();
                    if let Err(error) = result {
                        self.inner
                            .captures
                            .lock()
                            .unwrap()
                            .event(&launch_id, &token, CaptureEvent::End)
                            .ok();
                        self.agent_retire(std::slice::from_ref(&launch_id));
                        self.inner.channels.reconcile_retired_work();
                        let _ = self.publish_capture_change(&launch);
                        return Err(error);
                    }
                    binding_changed
                };
                if reports_binding {
                    self.inner.channels.invalidate();
                    if binding_changed {
                        self.role_launches_changed();
                    }
                    let binding = self.inner.captures.lock().unwrap().launches[&launch_id]
                        .binding_snapshot();
                    if let Some((workspace, target)) = coordinator {
                        self.queue_coordinator_restore(&workspace, target);
                    }
                    Ok(json!({"accepted":true, "binding":binding}))
                } else {
                    Ok(json!({"accepted":true}))
                }
            }
            Operation::HarnessContext { launch_id, token } => {
                let launch = self
                    .inner
                    .captures
                    .lock()
                    .unwrap()
                    .lookup(&launch_id, &token)?;
                harness::validate_callback(peer, &launch)?;
                let (active, cwd) = foreground_context(&launch)?;
                let state = self.inner.state.lock().unwrap();
                healthy(&state)?;
                ensure!(!state.closing, SessionClosing("daemon is shutting down"));
                let pane = state
                    .record
                    .registry
                    .panes
                    .iter()
                    .find(|p| p.id == launch.grant.pane_id && p.status == PaneStatus::Running)
                    .context("launch pane is not running")?;
                let workspace = pane.workspace_id.as_ref().and_then(|id| {
                    state
                        .record
                        .registry
                        .workspaces
                        .iter()
                        .find(|w| &w.id == id)
                });
                let native = launch.managed.conversation.as_ref().map(|c| c.id.as_str());
                Ok(
                    json!({"launch_id":launch.grant.launch_id,"harness":launch.grant.kind.as_str(),"active":active,"session_id":native,"conversation":launch.managed.conversation,"pane_id":pane.id,"workspace_id":pane.workspace_id,"window_id":pane.window_id,"workspace_name":workspace.map(|w| w.name.as_str()),"cwd":cwd.as_deref().map(bkpr_protocol::path_wire::WirePath)}),
                )
            }
            operation => return self.request(Request::new(operation)),
        }.map(Payload::Control)
    }
    pub(super) fn capture_pane(&self, pane_id: &str) -> Result<Pane> {
        let state = self.inner.state.lock().unwrap();
        healthy(&state)?;
        ensure!(!state.closing, SessionClosing("daemon is shutting down"));
        ensure!(!state.closing_panes.contains(pane_id), "pane is closing");
        ensure!(
            !state.closing_document_panes.contains(pane_id),
            "pane document is closing"
        );
        ensure!(
            state
                .record
                .registry
                .panes
                .iter()
                .any(|p| p.id == pane_id && p.status == PaneStatus::Running),
            "launch pane is not running"
        );
        let pane = state
            .live
            .get(pane_id)
            .context("launch pane is unavailable")?;
        ensure!(
            !pane.shared.finished.load(Ordering::Acquire),
            "launch pane execution ended"
        );
        Ok(pane.clone())
    }
    fn begin_capture(
        &self,
        peer: &Peer,
        kind: HarnessKind,
        is_connected: &dyn Fn() -> bool,
    ) -> Result<Value> {
        self.inner.agents.check_health()?;
        ensure!(kind.is_managed(), "harness is recognition-only");
        let environment = self
            .inner
            .spawn_environment
            .lock()
            .unwrap()
            .clone()
            .context("managed harnesses are not configured")?;
        let mut caller = peer.current()?;
        ensure!(
            caller.tty != 0 && proc::is_launcher(caller.pid, &environment.executable, kind)?,
            "capture begin requires selected bkpr launcher on a PTY"
        );
        ensure!(is_connected(), "capture caller disconnected");
        let select = |caller: &Process| -> Result<Option<(String, Pane, Process)>> {
            let mut selected = None;
            for (id, pane, root) in self.running_panes() {
                if !proc::foreground(caller, &root) {
                    continue;
                }
                let Ok(chain) = harness::ancestry(caller, &root) else {
                    continue;
                };
                harness::reject_nested(&chain[1..], kind, true)?;
                ensure!(selected.is_none(), "ambiguous capture pane");
                selected = Some((id, pane, root));
            }
            Ok(selected)
        };
        let mut selected = select(&caller)?;
        if selected.is_none() {
            // A fast root can request capture before spawn_with_id returns, so
            // no pending root need exist yet. Waiting confers no authority.
            let state = self.inner.state.lock().unwrap();
            healthy(&state)?;
            #[cfg(test)]
            if state.spawning > 0
                && let Some(entered) = self.inner.capture_admission_wait.lock().unwrap().take()
            {
                let _ = entered.try_send(());
            }
            let (state, deadline) = self
                .inner
                .changed
                .wait_timeout_while(state, Duration::from_secs(8), |state| {
                    state.spawning > 0 && !state.closing && state.durability_error.is_none()
                })
                .unwrap();
            healthy(&state)?;
            ensure!(!state.closing, SessionClosing("daemon is shutting down"));
            ensure!(
                !deadline.timed_out() || state.spawning == 0,
                "capture admission timed out while pane spawn is pending"
            );
            drop(state);
            ensure!(is_connected(), "capture caller disconnected");
            caller = peer.current()?;
            ensure!(
                caller.tty != 0 && proc::is_launcher(caller.pid, &environment.executable, kind)?,
                "capture caller changed during pane admission"
            );
            selected = select(&caller)?;
        }
        let (id, pane, root) =
            selected.context("capture caller is not a live foreground pane descendant")?;
        // Validate existing live roots without holding the capability store over process I/O.
        let existing = self
            .inner
            .captures
            .lock()
            .unwrap()
            .launches
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for launch in &existing {
            if launch.grant.pane_id == id && harness::ancestry(&caller, &launch.root).is_ok() {
                bail!("nested managed launch");
            }
        }
        ensure!(is_connected(), "capture caller disconnected before grant");
        caller = peer.current()?;
        ensure!(
            proc::is_launcher(caller.pid, &environment.executable, kind)?
                && proc::foreground(&caller, &root),
            "capture caller changed before grant"
        );
        let chain = harness::ancestry(&caller, &root)?;
        harness::reject_nested(&chain[1..], kind, true)?;
        let cwd = proc::cwd(caller.pid)?.context("capture working directory unavailable")?;
        let transaction = self.inner.transaction.lock().unwrap();
        self.capture_pane(&id)?;
        let grant =
            self.inner
                .captures
                .lock()
                .unwrap()
                .insert(caller.clone(), root, id.clone(), kind)?;
        let managed = self
            .inner
            .captures
            .lock()
            .unwrap()
            .lookup(&grant.launch_id, &grant.token)?
            .managed;
        let launch = self
            .inner
            .captures
            .lock()
            .unwrap()
            .lookup(&grant.launch_id, &grant.token)?;
        if let Err(error) = self.agent_register(&launch, &cwd) {
            self.inner
                .captures
                .lock()
                .unwrap()
                .event(&grant.launch_id, &grant.token, CaptureEvent::End)
                .ok();
            return Err(error);
        }
        if let Err(error) = self.recovery_begin(&id) {
            self.inner
                .captures
                .lock()
                .unwrap()
                .event(&grant.launch_id, &grant.token, CaptureEvent::End)
                .ok();
            self.agent_retire(std::slice::from_ref(&grant.launch_id));
            return Err(error);
        }
        drop(transaction);
        if let Err(error) = self.publish_facts(
            &id,
            &pane,
            Some(cwd.clone()),
            Some(HarnessInfo {
                kind,
                pid: caller.pid as u32,
                birth: caller.identity,
                cwd,
                managed: Some(managed),
                launch_selector: None,
                durable_integration: None,
                integration_resolved: true,
            }),
            None,
        ) {
            self.inner
                .captures
                .lock()
                .unwrap()
                .event(&grant.launch_id, &grant.token, CaptureEvent::End)
                .ok();
            self.agent_retire(std::slice::from_ref(&grant.launch_id));
            return Err(error);
        }
        Ok(serde_json::to_value(grant)?)
    }
    fn publish_model_observation(
        &self,
        launch: &Launch,
        lifetime: &crate::control_lease::ProcessLifetime,
        conversation: &NativeConversation,
        model: Option<HarnessModel>,
    ) -> Result<()> {
        if let Some(model) = &model {
            model.validate()?;
            ensure!(
                !std::iter::once(model.id.as_str())
                    .chain(model.provider.as_deref())
                    .chain(model.label.as_deref())
                    .any(|value| value.contains(&launch.grant.token)),
                "native model contains private capability"
            );
        }
        let _transaction = self.inner.transaction.lock().unwrap();
        let mut state = self.inner.state.lock().unwrap();
        healthy(&state)?;
        ensure!(
            !state.closing
                && !state.closing_panes.contains(&launch.grant.pane_id)
                && !state.closing_document_panes.contains(&launch.grant.pane_id)
                && lifetime.is_alive()
                && state
                    .live
                    .get(&launch.grant.pane_id)
                    .is_some_and(|pane| !pane.shared.finished.load(Ordering::Acquire)),
            "model reporting launch exited"
        );
        let mut captures = self.inner.captures.lock().unwrap();
        captures.authorize(launch)?;
        let current = &mut captures
            .launches
            .get_mut(&launch.grant.launch_id)
            .unwrap()
            .managed;
        ensure!(
            current.conversation.as_ref() == Some(conversation),
            "native model binding generation changed"
        );
        if current.model.as_deref() == model.as_ref() {
            return Ok(());
        }
        let registry = &mut state.record.registry;
        let visible = registry
            .panes
            .iter_mut()
            .find(|pane| pane.id == launch.grant.pane_id && pane.status == PaneStatus::Running)
            .and_then(|pane| pane.harness.as_mut())
            .and_then(|harness| harness.managed.as_mut())
            .filter(|visible| {
                visible.launch_id == current.launch_id
                    && visible.conversation.as_ref() == Some(conversation)
            });
        let model = model.map(Arc::new);
        let roster_changed = visible.is_some();
        if let Some(visible) = visible {
            registry.revision = next_revision(registry.revision)?;
            visible.model = model.clone();
            self.inner.changed.notify_all();
        }
        current.model = model;
        drop(captures);
        drop(state);
        drop(_transaction);
        if roster_changed {
            self.role_roster_changed();
        }
        Ok(())
    }
    fn publish_capture_change(&self, original: &Launch) -> Result<()> {
        let pane = self.capture_pane(&original.grant.pane_id)?;
        let mut notification_capture = pane.shared.notification_capture.lock().unwrap();
        let mut state = self.inner.state.lock().unwrap();
        ensure!(
            !state.closing && !pane.shared.finished.load(Ordering::Acquire),
            "pane execution ended"
        );
        let captures = self.inner.captures.lock().unwrap();
        let info = state
            .record
            .registry
            .panes
            .iter_mut()
            .find(|p| p.id == original.grant.pane_id && p.status == PaneStatus::Running)
            .context("capture pane ended")?;
        let Some(visible) = &info.harness else {
            return Ok(());
        };
        if visible
            .managed
            .as_ref()
            .is_none_or(|m| m.launch_id != original.grant.launch_id)
        {
            return Ok(());
        }
        let managed = captures
            .launches
            .get(&original.grant.launch_id)
            .map(|l| l.managed.clone());
        if visible.managed == managed {
            return Ok(());
        }
        let authority_changed =
            super::notification_capture::managed_authority(visible.managed.as_ref())
                != super::notification_capture::managed_authority(managed.as_ref());
        let first_binding = visible
            .managed
            .as_ref()
            .is_some_and(|managed| managed.conversation.is_none())
            && managed
                .as_ref()
                .and_then(|managed| managed.conversation.as_ref())
                .is_some_and(|conversation| conversation.generation == 1);
        let ended = managed.is_none();
        if ended {
            info.harness = None;
        } else {
            info.harness.as_mut().unwrap().managed = managed;
        }
        if ended {
            info.harness_status = None;
            info.harness_status_changed_at_ms = None;
            let mut published = pane.shared.published.lock().unwrap();
            published.recovery_title.end();
            pane.shared.status_epoch.fetch_add(1, Ordering::AcqRel);
            published.status.clear();
            published.status_changed_at_ms.clear();
            published.program_identity = info.harness.as_ref().map(|h| ProcessIdentity {
                pid: h.pid,
                birth: h.birth.clone(),
            });
            pane.shared.status_reset.store(true, Ordering::Release);
            pane.shared.changes.notify();
        } else {
            let mut published = pane.shared.published.lock().unwrap();
            if authority_changed {
                if info.harness.as_ref().is_none_or(|harness| {
                    harness
                        .managed
                        .as_ref()
                        .is_none_or(|managed| managed.conversation.is_none())
                }) {
                    published.recovery_title.end();
                }
                pane.shared.status_epoch.fetch_add(1, Ordering::AcqRel);
                // The launch can emit OSC before its first conversation is bound.
                // Keep those foreground records, but still fence old notification feeds.
                if !first_binding {
                    published.status.clear();
                    published.status_changed_at_ms.clear();
                    pane.shared.status_reset.store(true, Ordering::Release);
                }
            }
            let (summary, changed_at_ms) =
                visible_status(info.harness.as_ref(), &published, &captures);
            info.harness_status = summary.cloned();
            info.harness_status_changed_at_ms = changed_at_ms;
        }
        state.record.registry.revision = next_revision(state.record.registry.revision)?;
        self.inner.changed.notify_all();
        drop(captures);
        drop(state);
        if authority_changed {
            notification_capture.invalidate();
        }
        Ok(())
    }
    fn running_panes(&self) -> Vec<(String, Pane, Process)> {
        let panes = {
            let state = self.inner.state.lock().unwrap();
            if state.closing {
                return Vec::new();
            }
            state
                .live
                .iter()
                .map(|(id, pane)| (id.clone(), pane.clone()))
                .collect::<Vec<_>>()
        };
        panes
            .into_iter()
            .filter_map(|(id, pane)| {
                if pane.shared.finished.load(Ordering::Acquire) {
                    return None;
                }
                let root = pane.shared.root.lock().unwrap().clone()?;
                Some((id, pane, root))
            })
            .collect()
    }
    /// Resolve a launch's selector and cached integration observation, queueing a probe on miss.
    fn observe_launch(
        &self,
        pane_id: &str,
        kind: HarnessKind,
        pid: u32,
        birth: &str,
        cwd: Option<&Path>,
        probe_integration: bool,
    ) -> (Option<String>, Option<bool>, bool) {
        let key = IntegrationKey {
            pane_id: pane_id.to_owned(),
            kind: kind.as_str(),
            pid,
            birth: birth.to_owned(),
        };
        let now = self
            .inner
            .integration_tick
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        {
            let mut observations = self.inner.integration_observations.lock().unwrap();
            if let Some(observation) = observations.get_mut(&key) {
                observation.last_used = now;
                return observation_resolved(observation);
            }
        }
        if !probe_integration {
            return (None, None, false);
        }
        let selector = proc::launch_selector(pid as i32, kind);
        let (home, isolated_environment) = {
            let state = self.inner.state.lock().unwrap();
            let Some(info) = state
                .record
                .registry
                .panes
                .iter()
                .find(|info| info.id == pane_id)
            else {
                return (selector, None, true);
            };
            (info.home.clone(), info.isolated_environment)
        };
        let data_root = harness::integration_data_root(&home, isolated_environment);
        let sender = {
            let mut slot = self.inner.integration_sender.lock().unwrap();
            if slot.is_none() {
                *slot = super::integration_sender();
            }
            slot.clone()
        };
        let Some(sender) = sender else {
            return (selector, None, true);
        };
        let mut observations = self.inner.integration_observations.lock().unwrap();
        if let Some(observation) = observations.get_mut(&key) {
            observation.last_used = now;
            return observation_resolved(observation);
        }
        let full = observations.len() >= super::MAX_INTEGRATION_OBSERVATIONS;
        let mut resolved = self.inner.integration_overflowed.load(Ordering::Acquire);
        if full {
            self.inner
                .integration_overflowed
                .store(true, Ordering::Release);
            if !super::evict_resolved_observation(&mut observations) {
                return (selector, None, true);
            }
            resolved = true;
        }
        observations.insert(
            key.clone(),
            IntegrationObservation {
                launch_selector: selector.clone(),
                durable: None,
                pending: true,
                resolved,
                last_used: now,
                started_at: std::time::Instant::now(),
            },
        );
        let probe = IntegrationProbe {
            key: key.clone(),
            kind,
            pid: pid as i32,
            data_root,
            cwd: cwd.map(Path::to_path_buf),
            selector: selector.clone(),
        };
        let task = super::IntegrationTask {
            probe,
            owner: std::sync::Arc::downgrade(&self.inner),
            #[cfg(test)]
            hook: self.inner.integration_probe_hook.lock().unwrap().clone(),
        };
        if sender.try_send(task).is_err() {
            if let Some(entry) = observations.get_mut(&key) {
                entry.pending = false;
                entry.resolved = true;
                entry.durable = None;
            }
            return (selector, None, true);
        }
        (selector, None, resolved)
    }
    fn publish_facts(
        &self,
        id: &str,
        pane: &Pane,
        cwd: Option<PathBuf>,
        harness: Option<HarnessInfo>,
        expected_capture_version: Option<u64>,
    ) -> Result<()> {
        self.publish_process_facts(id, pane, cwd, harness, expected_capture_version, false)
            .map(|_| ())
    }

    // False requests a full observation before publishing a foreground transition.
    fn publish_process_facts(
        &self,
        id: &str,
        pane: &Pane,
        cwd: Option<PathBuf>,
        mut harness: Option<HarnessInfo>,
        expected_capture_version: Option<u64>,
        scoped: bool,
    ) -> Result<bool> {
        let _transaction = self.inner.transaction.lock().unwrap();
        let mut notification_capture = pane.shared.notification_capture.lock().unwrap();
        let mut state = self.inner.state.lock().unwrap();
        let captures = self.inner.captures.lock().unwrap();
        if expected_capture_version.is_some_and(|expected| captures.version != expected) {
            return Ok(true);
        }
        ensure!(
            !state.closing && !pane.shared.finished.load(Ordering::Acquire),
            "pane execution ended"
        );
        ensure!(
            state
                .live
                .get(id)
                .is_some_and(|current| Arc::ptr_eq(&current.shared, &pane.shared)),
            "pane execution replaced"
        );
        // Observation runs outside locks. Reconcile its cloned binding with push events:
        // a delayed scan must neither resurrect End nor overwrite a newer generation.
        if let Some(observed) = &mut harness
            && let Some(managed) = &observed.managed
        {
            let Some(live) = captures.launches.get(&managed.launch_id) else {
                return Ok(true);
            };
            observed.managed = Some(live.managed.clone());
        }
        let native = harness.as_ref().and_then(|harness| {
            harness
                .managed
                .as_ref()?
                .conversation
                .as_ref()
                .map(|conversation| (harness.kind, conversation.id.as_str()))
        });
        let index = state
            .record
            .registry
            .panes
            .iter()
            .position(|p| p.id == id && p.status == PaneStatus::Running)
            .context("pane execution ended")?;
        let info = &state.record.registry.panes[index];
        let notification_changed = info.harness.as_ref().map(|h| {
            (
                h.kind,
                h.pid,
                &h.birth,
                super::notification_capture::managed_authority(h.managed.as_ref()),
            )
        }) != harness.as_ref().map(|h| {
            (
                h.kind,
                h.pid,
                &h.birth,
                super::notification_capture::managed_authority(h.managed.as_ref()),
            )
        });
        if scoped && notification_changed && info.harness.is_some() {
            return Ok(false);
        }
        if let Some(cwd) = cwd.as_deref() {
            directories::queue(&mut state, id, pane, cwd, native);
        }
        let info = &mut state.record.registry.panes[index];
        if info.foreground_cwd == cwd && info.harness == harness {
            return Ok(true);
        }
        let identity = harness.as_ref().map(|h| ProcessIdentity {
            pid: h.pid,
            birth: h.birth.clone(),
        });
        let old_launch = info
            .harness
            .as_ref()
            .and_then(|h| h.managed.as_ref())
            .map(|m| m.launch_id.as_str());
        let new_launch = harness
            .as_ref()
            .and_then(|h| h.managed.as_ref())
            .map(|m| m.launch_id.as_str());
        let roster_changed = old_launch != new_launch;
        let initial_child = old_launch.zip(new_launch).is_some_and(|(old_id, new_id)| {
            old_id == new_id
                && super::notification_capture::managed_authority(
                    info.harness.as_ref().and_then(|h| h.managed.as_ref()),
                ) == super::notification_capture::managed_authority(
                    harness.as_ref().and_then(|h| h.managed.as_ref()),
                )
                && captures.launches.get(new_id).is_some_and(|launch| {
                    info.harness.as_ref().is_some_and(|old| {
                        old.pid == launch.root.pid as u32 && old.birth == launch.root.identity
                    }) && harness
                        .as_ref()
                        .is_some_and(|new| new.kind == launch.grant.kind)
                })
        });
        {
            let mut published = pane.shared.published.lock().unwrap();
            if published.program_identity != identity || notification_changed {
                pane.shared.status_epoch.fetch_add(1, Ordering::AcqRel);
                if !initial_child {
                    published.status.clear();
                    published.status_changed_at_ms.clear();
                    pane.shared.status_reset.store(true, Ordering::Release);
                }
                published.program_identity = identity;
                pane.shared.changes.notify();
            }
            let (summary, changed_at_ms) = visible_status(harness.as_ref(), &published, &captures);
            info.harness_status_changed_at_ms = changed_at_ms;
            if info.harness_status.as_ref() != summary {
                info.harness_status = summary.cloned();
            }
        }
        let project_cwd = cwd.as_deref().unwrap_or(&info.cwd);
        let previous_cwd = super::project::effective_cwd(info);
        if previous_cwd != project_cwd {
            let mut epochs = self.inner.ci_inputs.lock().unwrap();
            let epoch = self
                .inner
                .ci_input_generation
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                .wrapping_add(1);
            epochs.insert(previous_cwd.to_owned(), epoch);
            epochs.insert(project_cwd.to_owned(), epoch);
        }
        if info
            .project
            .as_ref()
            .is_none_or(|snapshot| snapshot.cwd != project_cwd)
        {
            info.project = Some(super::project::loading(project_cwd));
        }
        info.foreground_cwd = cwd;
        info.harness = harness;
        state.record.registry.revision = next_revision(state.record.registry.revision)?;
        self.inner.changed.notify_all();
        let _ = self.inner.project_wake.try_send(());
        self.inner
            .ci_input_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let _ = self.inner.ci_wake.try_send(());
        drop(captures);
        drop(state);
        drop(_transaction);
        if roster_changed {
            self.role_roster_changed();
        }
        if notification_changed && let Some(service) = self.inner.notifications.get() {
            notification_capture.withdraw(service);
        }
        Ok(true)
    }
    pub(super) fn start_observer(&self) -> Result<()> {
        if self.inner.observer_started.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let observation = match proc::ObservationLease::acquire() {
            Ok(lease) => lease,
            Err(error) => {
                self.inner.observer_started.store(false, Ordering::Release);
                return Err(error);
            }
        };
        let weak = Arc::downgrade(&self.inner);
        let status_events = self.inner.status_events.clone();
        let spawned = thread::Builder::new()
            .name("bkpr-processes".into())
            .spawn(move || {
                let _observation = observation;
                let mut next_process = std::time::Instant::now();
                loop {
                    let Some(inner) = weak.upgrade() else {
                        break;
                    };
                    if Arc::strong_count(&inner) == 1 {
                        break;
                    }
                    let registry = Registry {
                        inner,
                        fresh: false,
                        lifecycle_owner: false,
                    };
                    {
                        let state = registry.inner.state.lock().unwrap();
                        if state.closing {
                            break;
                        }
                        if state.spawning == 0
                            && !state
                                .live
                                .values()
                                .any(|p| !p.shared.finished.load(Ordering::Acquire))
                        {
                            // Commit and this decision share state: a later spawn observes false
                            // and starts a new observer. No polling deadline while there is no work.
                            registry
                                .inner
                                .observer_started
                                .store(false, Ordering::Release);
                            break;
                        }
                    }
                    if std::time::Instant::now() >= next_process {
                        registry.observe_processes();
                        let _ = registry.flush_directories();
                        next_process = std::time::Instant::now() + Duration::from_millis(200);
                    }
                    registry.refresh_status_summaries();
                    drop(registry);
                    // OSC invalidations wake metadata-only work, never another process scan.
                    let _ = status_events.recv_timeout(
                        next_process.saturating_duration_since(std::time::Instant::now()),
                    );
                }
            });
        if let Err(error) = spawned {
            self.inner.observer_started.store(false, Ordering::Release);
            return Err(error.into());
        }
        Ok(())
    }
    fn refresh_status_summaries(&self) {
        let panes = {
            let state = self.inner.state.lock().unwrap();
            if state.closing {
                return;
            }
            state
                .live
                .iter()
                .filter(|(_, pane)| pane.shared.status_dirty.swap(false, Ordering::AcqRel))
                .map(|(id, pane)| (id.clone(), pane.clone()))
                .collect::<Vec<_>>()
        };
        for (id, pane) in panes {
            let _transaction = self.inner.transaction.lock().unwrap();
            let mut state = self.inner.state.lock().unwrap();
            if state.closing {
                return;
            }
            if !state
                .live
                .get(&id)
                .is_some_and(|current| Arc::ptr_eq(&current.shared, &pane.shared))
            {
                continue;
            }
            let automatic_title = state.record.automatic_titles.contains(&id);
            let captures = self.inner.captures.lock().unwrap();
            let registry = &mut state.record.registry;
            let Some(info) = registry
                .panes
                .iter_mut()
                .find(|info| info.id == id && info.status == PaneStatus::Running)
            else {
                continue;
            };
            let mut published = pane.shared.published.lock().unwrap();
            let title_changed = std::mem::take(&mut published.title_changed);
            let (summary, changed_at_ms) =
                visible_status(info.harness.as_ref(), &published, &captures);
            if info.harness_status.as_ref() != summary
                || info.harness_status_changed_at_ms != changed_at_ms
                || (automatic_title && title_changed)
            {
                let Some(revision) = registry.revision.checked_add(1) else {
                    continue;
                };
                info.harness_status = summary.cloned();
                info.harness_status_changed_at_ms = changed_at_ms;
                registry.revision = revision;
                self.inner.changed.notify_all();
            }
        }
    }
    pub(super) fn observe_processes(&self) {
        self.observe_processes_with_options(
            |panes| {
                #[cfg(target_os = "linux")]
                return proc::pane_snapshot(panes.iter().map(|(_, _, root)| root)).ok();
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = panes;
                    None
                }
            },
            true,
        );
    }

    /// Observe recovery directories from a full process snapshot before termination.
    pub(super) fn checkpoint_processes(&self) {
        self.observe_processes_with_options(|_| None, false);
    }

    #[cfg(test)]
    fn observe_processes_with(
        &self,
        scoped_snapshot: impl FnOnce(&[(String, Pane, Process)]) -> Option<HashMap<i32, Process>>,
    ) {
        self.observe_processes_with_options(scoped_snapshot, true);
    }

    fn observe_processes_with_options(
        &self,
        scoped_snapshot: impl FnOnce(&[(String, Pane, Process)]) -> Option<HashMap<i32, Process>>,
        probe_integration: bool,
    ) {
        let panes = self.running_panes();
        if panes.is_empty() {
            return;
        }
        let (launches, mut version) = {
            let captures = self.inner.captures.lock().unwrap();
            (
                captures.launches.values().cloned().collect::<Vec<_>>(),
                captures.version,
            )
        };
        let clear_facts = |version| {
            for (id, pane, _) in &panes {
                let _ = self.publish_facts(id, pane, None, None, Some(version));
            }
        };
        let scoped = scoped_snapshot(&panes);
        let shared;
        let table: &HashMap<i32, Process> = if let Some(table) = &scoped {
            table
        } else {
            shared = match proc::fresh_snapshot() {
                Ok(table) => table,
                Err(_) => {
                    clear_facts(version);
                    return;
                }
            };
            &shared
        };
        let mut valid_launches = Vec::new();
        let mut stale = Vec::new();
        for launch in launches {
            // Discovery can miss children during concurrent exits. Only an
            // independent inspection after this launch list can retire authority.
            #[cfg(target_os = "linux")]
            let valid = match proc::launch_in_pane(&launch.root, &launch.pane_root) {
                Ok(valid) => valid,
                Err(_) => {
                    clear_facts(version);
                    return;
                }
            };
            #[cfg(not(target_os = "linux"))]
            let valid = table.get(&launch.root.pid).is_some_and(|p| {
                p.identity == launch.root.identity
                    && p.parent == launch.root.parent
                    && p.tty == launch.root.tty
                    && table
                        .get(&launch.pane_root.pid)
                        .is_some_and(|r| r.identity == launch.pane_root.identity)
                    && proc::lineage(p, &launch.pane_root, table).is_some()
            });
            if valid {
                valid_launches.push(launch);
            } else {
                stale.push(launch.grant.launch_id);
            }
        }
        if !stale.is_empty() {
            self.agent_retire(&stale);
            let mut captures = self.inner.captures.lock().unwrap();
            if captures.version != version {
                return;
            }
            for id in stale {
                captures.retire_launch(&id);
            }
            captures.version = captures.version.wrapping_add(1);
            version = captures.version;
            drop(captures);
            self.inner.channels.reconcile_retired_work();
            self.role_launches_changed();
        }
        if !self.publish_process_sample(
            &panes,
            &valid_launches,
            table,
            version,
            scoped.is_some(),
            probe_integration,
        ) && let Ok(full) = proc::fresh_snapshot()
        {
            self.publish_process_sample(
                &panes,
                &valid_launches,
                &full,
                version,
                false,
                probe_integration,
            );
        }
    }

    fn publish_process_sample(
        &self,
        panes: &[(String, Pane, Process)],
        valid_launches: &[Launch],
        table: &HashMap<i32, Process>,
        version: u64,
        scoped: bool,
        probe_integration: bool,
    ) -> bool {
        let mut foreground: HashMap<u64, Vec<&Process>> = HashMap::new();
        for p in table
            .values()
            .filter(|p| !p.stopped && p.tty != 0 && p.group == p.foreground)
        {
            foreground.entry(p.tty).or_default().push(p);
        }
        let mut kinds = HashMap::new();
        for (id, pane, root) in panes {
            let publish = |cwd, harness| {
                self.publish_process_facts(id, pane, cwd, harness, Some(version), scoped)
                    .unwrap_or(true)
            };
            let Some(current_root) = table
                .get(&root.pid)
                .filter(|p| p.identity == root.identity && p.tty == root.tty)
            else {
                if !publish(None, None) {
                    return false;
                }
                continue;
            };
            let mut selected: Option<(usize, &Process, HarnessKind)> = None;
            let mut generic: Option<(usize, &Process)> = None;
            for candidate in foreground.get(&current_root.tty).into_iter().flatten() {
                let Some(chain) = proc::lineage(candidate, current_root, table) else {
                    continue;
                };
                let depth = chain.len();
                if generic
                    .as_ref()
                    .is_none_or(|(d, p)| (depth, candidate.pid) < (*d, p.pid))
                {
                    generic = Some((depth, candidate));
                }
                let kind = *kinds
                    .entry(candidate.pid)
                    .or_insert_with(|| proc::kind(candidate.pid).ok().flatten());
                if let Some(kind) = kind
                    && selected
                        .as_ref()
                        .is_none_or(|(d, p, _)| (depth, candidate.pid) < (*d, p.pid))
                {
                    selected = Some((depth, candidate, kind));
                }
            }
            let mut managed = None;
            if let Some((_, process, kind)) = selected {
                managed = valid_launches
                    .iter()
                    .find(|l| {
                        l.grant.pane_id == *id
                            && l.grant.kind == kind
                            && proc::lineage(process, &l.root, table).is_some_and(|chain| {
                                // A foreground nested job must not borrow an outer/background
                                // harness's exact conversation merely because it is a descendant.
                                chain
                                    .iter()
                                    .skip(1)
                                    .all(|ancestor| matches!(proc::kind(ancestor.pid), Ok(None)))
                            })
                    })
                    .cloned();
            } else if let Some(launch) = valid_launches.iter().find(|l| {
                l.grant.pane_id == *id
                    && table.get(&l.root.pid).is_some_and(|p| {
                        p.identity == l.root.identity && proc::foreground(p, current_root)
                    })
            }) {
                selected = table
                    .get(&launch.root.pid)
                    .map(|p| (0, p, launch.grant.kind));
                managed = Some(launch.clone());
            }
            let process = selected
                .as_ref()
                .map(|(_, p, _)| *p)
                .or_else(|| generic.map(|(_, p)| p));
            let Some(process) = process else {
                if !publish(None, None) {
                    return false;
                }
                continue;
            };
            let cwd = proc::cwd(process.pid).ok().flatten();
            let live =
                proc::lineage(process, current_root, table).is_some_and(|chain| proc::live(&chain));
            if !live {
                if !publish(None, None) {
                    return false;
                }
                continue;
            }
            let unmanaged = managed.is_none();
            let info = selected.and_then(|(_, p, kind)| {
                let cwd = cwd.clone()?;
                let (launch_selector, durable_integration, integration_resolved) = if unmanaged {
                    self.observe_launch(
                        id,
                        kind,
                        p.pid as u32,
                        &p.identity,
                        Some(&cwd),
                        probe_integration,
                    )
                } else {
                    (None, None, true)
                };
                Some(HarnessInfo {
                    kind,
                    pid: p.pid as u32,
                    birth: p.identity.clone(),
                    cwd,
                    managed: managed.map(|l| l.managed),
                    launch_selector,
                    durable_integration,
                    integration_resolved,
                })
            });
            if !publish(cwd, info) {
                return false;
            }
        }
        true
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;

fn binding_cwd(launch: &Launch, callback_chain: &[Process]) -> Result<PathBuf> {
    // Native hooks may call directly, while IPC adapters report from the supervisor.
    // Neither case may silently replace the native child's CWD with the wrapper's.
    for process in callback_chain {
        if proc::binding_kind(process.pid)? == Some(launch.grant.kind) {
            let cwd = proc::cwd(process.pid)?.context("native working directory unavailable")?;
            ensure!(
                proc::live(callback_chain),
                "native callback lineage changed during binding"
            );
            return Ok(cwd);
        }
    }
    let table = proc::fresh_snapshot()?;
    let root = table
        .get(&launch.root.pid)
        .filter(|root| root.identity == launch.root.identity)
        .context("launch root exited during binding")?;
    let mut selected: Option<(usize, &Process)> = None;
    let mut ambiguous = false;
    let mut classification_fault: Option<(usize, anyhow::Error)> = None;
    for candidate in table.values() {
        let Some(chain) = proc::lineage(candidate, root, &table) else {
            continue;
        };
        if selected.is_some_and(|(depth, _)| depth < chain.len()) {
            continue;
        }
        match proc::binding_kind(candidate.pid) {
            Ok(Some(kind)) if kind == launch.grant.kind => {}
            Ok(_) => continue,
            Err(error) => {
                if classification_fault
                    .as_ref()
                    .is_none_or(|(depth, _)| chain.len() < *depth)
                {
                    classification_fault = Some((chain.len(), error));
                }
                continue;
            }
        }
        let mut nested = false;
        for ancestor in chain.iter().skip(1).take(chain.len().saturating_sub(2)) {
            if proc::kind(ancestor.pid)?.is_some() {
                nested = true;
                break;
            }
        }
        if nested {
            continue;
        }
        match selected {
            Some((depth, _)) if depth < chain.len() => {}
            Some((depth, _)) if depth == chain.len() => ambiguous = true,
            _ => {
                selected = Some((chain.len(), candidate));
                ambiguous = false;
            }
        }
    }
    // A deeper helper cannot replace the selected outer native process. Unknown
    // classifiers at its depth or above still fail closed, regardless of scan order.
    if let Some((depth, error)) = classification_fault
        && selected.is_none_or(|(selected_depth, _)| depth <= selected_depth)
    {
        return Err(error);
    }
    ensure!(!ambiguous, "native working directory is ambiguous");
    let native = selected
        .map(|(_, process)| process)
        .context("native process unavailable during binding")?;
    let cwd = proc::cwd(native.pid)?.context("native working directory unavailable")?;
    ensure!(
        proc::lineage(native, &launch.pane_root, &table).is_some_and(|chain| proc::live(&chain)),
        "native process lineage changed during binding"
    );
    Ok(cwd)
}

fn foreground_context(launch: &Launch) -> Result<(bool, Option<PathBuf>)> {
    let table = proc::fresh_snapshot()?;
    foreground_context_in(launch, &table)
}
pub(super) fn foreground_context_in(
    launch: &Launch,
    table: &HashMap<i32, Process>,
) -> Result<(bool, Option<PathBuf>)> {
    let pane_root = table
        .get(&launch.pane_root.pid)
        .filter(|p| p.identity == launch.pane_root.identity)
        .context("pane root exited")?;
    let mut selected: Option<(usize, &Process, HarnessKind)> = None;
    let mut classification_fault: Option<(usize, anyhow::Error)> = None;
    for candidate in table.values().filter(|p| proc::foreground(p, pane_root)) {
        let Some(chain) = proc::lineage(candidate, pane_root, table) else {
            continue;
        };
        if selected
            .as_ref()
            .is_some_and(|(depth, _, _)| *depth < chain.len())
        {
            continue;
        }
        let kind = match proc::kind(candidate.pid) {
            Ok(Some(kind)) => kind,
            Ok(None) => continue,
            Err(error) => {
                if classification_fault
                    .as_ref()
                    .is_none_or(|(depth, _)| chain.len() < *depth)
                {
                    classification_fault = Some((chain.len(), error));
                }
                continue;
            }
        };
        if selected
            .as_ref()
            .is_none_or(|(depth, p, _)| (chain.len(), candidate.pid) < (*depth, p.pid))
        {
            selected = Some((chain.len(), candidate, kind));
        }
    }
    if let Some((depth, error)) = classification_fault
        && selected
            .as_ref()
            .is_none_or(|(selected_depth, _, _)| depth <= *selected_depth)
    {
        return Err(error);
    }
    let process = if let Some((_, candidate, kind)) = selected {
        let chain = proc::lineage(candidate, &launch.root, table);
        if kind != launch.grant.kind
            || !chain.as_ref().is_some_and(|chain| {
                chain
                    .iter()
                    .skip(1)
                    .all(|p| matches!(proc::kind(p.pid), Ok(None)))
            })
        {
            return Ok((false, None));
        }
        candidate
    } else {
        let root = table
            .get(&launch.root.pid)
            .filter(|p| p.identity == launch.root.identity)
            .context("launch root exited")?;
        if !proc::foreground(root, pane_root) {
            return Ok((false, None));
        }
        root
    };
    let cwd = proc::cwd(process.pid)?;
    ensure!(
        proc::lineage(process, pane_root, table).is_some_and(|chain| proc::live(&chain)),
        "foreground context changed during observation"
    );
    Ok((true, cwd))
}

fn harness_summary<'a>(
    harness: Option<&HarnessInfo>,
    published: &'a crate::Published,
) -> Option<&'a ProgramStatus> {
    let harness = harness?;
    if published.lifecycle != "running"
        || !published
            .program_identity
            .as_ref()
            .is_some_and(|identity| identity.pid == harness.pid && identity.birth == harness.birth)
    {
        return None;
    }
    status_summary(
        harness.kind,
        published
            .status
            .iter()
            .map(|record| (record, record.app.as_deref())),
    )
}

pub(super) fn status_summary<'a>(
    kind: HarnessKind,
    records: impl Iterator<Item = (&'a ProgramStatus, Option<&'a str>)>,
) -> Option<&'a ProgramStatus> {
    records
        .filter(|(record, app)| {
            app.map_or(record.id.is_empty(), |app| {
                HarnessKind::from_command(app) == Some(kind)
            }) && matches!(
                record.state.as_str(),
                "error" | "blocked" | "working" | "done" | "idle"
            )
        })
        .max_by_key(|(record, _)| match record.state.as_str() {
            "error" => 3,
            "blocked" => 2,
            "working" => 1,
            _ => 0,
        })
        .map(|(record, _)| record)
}

fn visible_status<'a>(
    harness: Option<&HarnessInfo>,
    published: &'a crate::Published,
    captures: &'a harness::Captures,
) -> (Option<&'a ProgramStatus>, Option<u64>) {
    if let Some(harness) = harness
        && published.lifecycle == "running"
        && published
            .program_identity
            .as_ref()
            .is_some_and(|identity| identity.pid == harness.pid && identity.birth == harness.birth)
        && let Some(managed) = &harness.managed
        && let Some(binding) = &managed.conversation
        && let Some(launch) = captures.launches.get(&managed.launch_id)
        && launch.grant.kind == harness.kind
        && launch.managed.conversation.as_ref() == Some(binding)
        && let Some(channel) = captures.native_status.get(&managed.launch_id)
        && &channel.binding == binding
        && channel.origin.is_valid()
        && channel.launch.is_valid()
        && let Some(observation) = &channel.observation
    {
        return (Some(&observation.status), Some(observation.changed_at_ms));
    }
    let status = harness_summary(harness, published);
    let changed_at_ms =
        status.and_then(|status| published.status_changed_at_ms.get(&status.id).copied());
    (status, changed_at_ms)
}
