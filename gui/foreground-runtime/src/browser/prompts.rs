use super::{PaneBrowser, SessionEntry};
use crate::{ConsentAccess, EndpointRequest, FiniteWork};
use anyhow::{Context, Result};
use bkpr_foreground_transport::{Approval, Decision, watch_approvals};
use slint::Model;
use std::{
    collections::HashMap,
    rc::{Rc, Weak},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::{mpsc, oneshot, watch};

#[derive(Clone)]
struct Target {
    host: String,
    endpoint: Arc<EndpointRequest>,
    session: SessionEntry,
    eligibility: Arc<AtomicBool>,
}

impl Target {
    fn same(&self, other: &Self) -> bool {
        self.host == other.host
            && Arc::ptr_eq(&self.endpoint, &other.endpoint)
            && self.session == other.session
    }

    fn live(&self, other: &Self) -> bool {
        self.same(other) && Arc::ptr_eq(&self.eligibility, &other.eligibility)
    }
}

struct Source {
    target: Target,
    generation: u64,
    access: ConsentAccess,
    decisions: mpsc::Sender<Decision>,
}

enum Event {
    Snapshot {
        source: Arc<Source>,
        approvals: Vec<Approval>,
    },
    Ended {
        source: Arc<Source>,
        error: Option<String>,
    },
}

struct Pending {
    source: Arc<Source>,
    approval: Approval,
    dismissed: bool,
}

/// Foreground registered prompt sources; no request or decision survives their eligibility.
#[derive(Default)]
pub(super) struct Prompts {
    owner: Weak<PaneBrowser>,
    notice: Option<String>,
    desired: Option<watch::Sender<Vec<Target>>>,
    worker: Option<FiniteWork>,
    events: Option<slint::JoinHandle<()>>,
    receipt: Option<slint::JoinHandle<()>>,
    pending: Vec<Pending>,
    deciding: Option<(Arc<Source>, Approval)>,
}

impl Prompts {
    fn next(&self) -> Option<(&Arc<Source>, &Approval)> {
        self.pending
            .iter()
            .find(|p| !p.dismissed)
            .map(|p| (&p.source, &p.approval))
    }

    /// Withdraw current observations and decisions without changing window focus eligibility.
    pub(super) fn stop(&mut self) {
        if let Some(desired) = &self.desired {
            for target in desired.borrow().iter() {
                target.eligibility.store(false, Ordering::Release);
            }
            desired.send_replace(Vec::new());
        }
        self.pending.clear();
        self.notice = None;
        self.deciding = None;
        if let Some(receipt) = self.receipt.take() {
            receipt.abort();
        }
    }

    /// Withdraw sources and decisions, then join the observer worker or return its shutdown error.
    pub(super) fn shutdown(mut self) -> Result<()> {
        self.stop();
        self.desired.take();
        if let Some(events) = self.events.take() {
            events.abort();
        }
        if let Some(worker) = self.worker.take() {
            worker.worker.join()?;
        }
        Ok(())
    }
}

impl PaneBrowser {
    /// Withdraw visible consent and revoke pending OS access without replay.
    pub(super) fn pause_prompts(&self) {
        self.clipboard.borrow_mut().pause();
        self.prompts.borrow_mut().stop();
        self.view.set_backend_prompt_open(false);
        self.view.set_backend_prompt_busy(false);
    }

    fn start_prompt_worker(&self) -> Result<()> {
        if self.prompts.borrow().desired.is_some() {
            return Ok(());
        }
        let (desired, targets) = watch::channel(Vec::new());
        let (events, mut inbox) = mpsc::channel(16);
        let weak = self.prompts.borrow().owner.clone();
        let projection = slint::spawn_local(async move {
            while let Some(event) = inbox.recv().await {
                let Some(owner) = weak.upgrade() else { return };
                owner.prompt_event(event);
            }
        })?;
        let weak = self.prompts.borrow().owner.clone();
        let mut prompts = self.prompts.borrow_mut();
        FiniteWork::start(
            &mut prompts.worker,
            move || watch_targets(targets, events),
            move |result| {
                if let Some(owner) = weak.upgrade() {
                    owner.pause_prompts();
                    if let Err(error) = result {
                        owner
                            .view
                            .set_message(slint::format!("Backend prompts unavailable: {error:#}"));
                    }
                }
            },
        )?;
        prompts.desired = Some(desired);
        prompts.events = Some(projection);
        drop(prompts);
        Ok(())
    }

    /// Bind explicit consent decisions without starting network work.
    pub(super) fn bind_prompts(owner: &Rc<Self>) {
        let weak = Rc::downgrade(owner);
        owner.prompts.borrow_mut().owner = weak.clone();
        let dismiss_owner = weak.clone();
        owner.view.on_dismiss_backend_prompt(move || {
            let Some(owner) = dismiss_owner.upgrade() else {
                return;
            };
            if owner.view.get_backend_prompt_key().starts_with("join:") {
                let mut prompts = owner.prompts.borrow_mut();
                if let Some(pending) = prompts.pending.iter_mut().find(|p| !p.dismissed) {
                    pending.dismissed = true;
                }
                drop(prompts);
                owner.project_role_prompt();
            } else {
                owner.view.invoke_decide_backend_prompt(false);
            }
        });
        owner.view.on_decide_backend_prompt(move |approve| {
            if let Some(owner) = weak.upgrade() {
                if owner
                    .view
                    .get_backend_prompt_key()
                    .starts_with("clipboard:")
                {
                    owner.decide_clipboard(approve);
                } else {
                    owner.decide_role(approve);
                }
            }
        });
    }

    /// Reconcile observation with attached running sessions and native foreground eligibility.
    pub(super) fn reconcile_prompts(&self) {
        let mut targets = if !self.terminal_foreground.get()
            || self.backgrounded.get()
            || !self.view.get_can_connect()
        {
            Vec::new()
        } else {
            self.remotes
                .borrow()
                .connected
                .iter()
                .flat_map(|catalog| {
                    catalog
                        .sessions
                        .iter()
                        .enumerate()
                        .filter(|(index, session)| {
                            session.running
                                && catalog.row.attachment_flags.row_data(*index) == Some(true)
                        })
                        .map(|(_, session)| Target {
                            host: catalog.row.id.to_string(),
                            endpoint: catalog.endpoint.clone(),
                            session: session.clone(),
                            eligibility: Arc::new(AtomicBool::new(true)),
                        })
                })
                .collect::<Vec<_>>()
        };
        if !targets.is_empty()
            && let Err(error) = self.start_prompt_worker()
        {
            self.prompts.borrow_mut().notice =
                Some(format!("Backend confirmations unavailable: {error:#}"));
            targets.clear();
        }
        let mut prompts = self.prompts.borrow_mut();
        if let Some(desired) = &prompts.desired {
            let previous = desired.borrow();
            for old in previous.iter() {
                if !targets.iter().any(|target| old.same(target)) {
                    old.eligibility.store(false, Ordering::Release);
                }
            }
            for target in &mut targets {
                if let Some(old) = previous.iter().find(|old| old.same(target)) {
                    *target = old.clone();
                }
            }
        }
        prompts.pending.retain(|pending| {
            targets
                .iter()
                .any(|target| target.live(&pending.source.target))
        });
        if prompts
            .deciding
            .as_ref()
            .is_some_and(|(source, _)| !targets.iter().any(|target| target.live(&source.target)))
        {
            prompts.deciding = None;
            if let Some(receipt) = prompts.receipt.take() {
                receipt.abort();
            }
        }
        if let Some(desired) = &prompts.desired {
            desired.send_if_modified(|old| {
                if old.len() == targets.len() && old.iter().zip(&targets).all(|(a, b)| a.same(b)) {
                    return false;
                }
                *old = targets;
                true
            });
        }
        drop(prompts);
        self.project_role_prompt();
    }

    fn accepts_prompt(&self, source: &Source) -> bool {
        if self.backgrounded.get() || !self.view.get_can_connect() {
            return false;
        }
        let prompts = self.prompts.borrow();
        if !self.terminal_foreground.get()
            || !prompts.desired.as_ref().is_some_and(|desired| {
                desired
                    .borrow()
                    .iter()
                    .any(|target| target.live(&source.target))
            })
        {
            return false;
        }
        drop(prompts);
        self.remotes
            .borrow()
            .get(&source.target.host)
            .is_some_and(|catalog| {
                Arc::ptr_eq(&catalog.endpoint, &source.target.endpoint)
                    && catalog.attached_session(&source.target.session.session_id)
                        == Some(&source.target.session)
            })
    }

    fn prompt_event(&self, event: Event) {
        let source = match &event {
            Event::Snapshot { source, .. } | Event::Ended { source, .. } => source,
        };
        if !self.accepts_prompt(source) {
            return;
        }
        let mut prompts = self.prompts.borrow_mut();
        match event {
            Event::Snapshot { source, approvals } => {
                prompts.pending.retain(|pending| {
                    pending.source.generation != source.generation
                        || approvals.contains(&pending.approval)
                });
                for approval in approvals {
                    if !prompts.pending.iter().any(|pending| {
                        pending.source.generation == source.generation
                            && pending.approval == approval
                    }) {
                        prompts.pending.push(Pending {
                            source: source.clone(),
                            approval,
                            dismissed: false,
                        });
                    }
                }
            }
            Event::Ended { source, error } => {
                prompts
                    .pending
                    .retain(|pending| pending.source.generation != source.generation);
                if let Some(error) = error {
                    prompts.notice = Some(format!(
                        "{} · {}: backend confirmations unavailable: {error}",
                        source.target.endpoint.config.address, source.target.session.name
                    ));
                }
            }
        }
        drop(prompts);
        self.project_role_prompt();
    }

    /// Project the current consent or outcome notice into the shared modal.
    pub(super) fn project_role_prompt(&self) {
        let prompts = self.prompts.borrow();
        self.view.set_backend_prompt_details("".into());
        if let Some(notice) = &prompts.notice {
            self.view
                .set_backend_prompt_heading("Backend confirmation".into());
            self.view.set_backend_prompt_context("".into());
            self.view.set_backend_prompt_message(notice.as_str().into());
            self.view.set_backend_prompt_error("".into());
            self.view.set_backend_prompt_affirm("Close".into());
            self.view.set_backend_prompt_notice(true);
            self.view.set_backend_prompt_key("notice".into());
            self.view.set_backend_prompt_busy(false);
            self.view.set_backend_prompt_open(true);
            return;
        }
        if prompts.deciding.is_none() && self.project_clipboard_prompt() {
            return;
        }
        self.view.set_backend_prompt_error("".into());
        self.view.set_backend_prompt_notice(false);
        let Some((source, approval)) = prompts
            .deciding
            .as_ref()
            .map(|(source, approval)| (source, approval))
            .or_else(|| prompts.next())
        else {
            self.view.set_backend_prompt_open(false);
            self.view.set_backend_prompt_busy(false);
            return;
        };
        let (kind, heading, workspace, message, affirm) = match approval {
            Approval::Role(role) => {
                let replacement = role
                    .prior_holder
                    .as_ref()
                    .map(|holder| format!(" This replaces {}.", holder.display_name))
                    .unwrap_or_default();
                (
                    "role",
                    "Assign workspace Coordinator?",
                    role.workspace_name.clone(),
                    format!(
                        "{} requests permission to coordinate this workspace on your behalf. This does not grant additional access or bypass approvals.{replacement}",
                        role.participant.display_name
                    ),
                    "Assign Coordinator",
                )
            }
            Approval::Join(join) => {
                let name = prompt_line(&join.participant.display_name);
                let launch: String = join.requester.launch_id.chars().take(8).collect();
                let channel = prompt_line(&join.channel_name);
                let mut details = format!("Session   {name} ({launch})\nChannel   {channel}");
                if let Some(reason) = &join.reason {
                    details.push_str(&format!("\nIt says “{}”", prompt_line(reason)));
                }
                self.view.set_backend_prompt_details(details.into());
                (
                    "join",
                    "Join channel?",
                    prompt_line(&join.workspace_name),
                    "Joining lets this session read all earlier posts.".into(),
                    "Allow join",
                )
            }
        };
        self.view.set_backend_prompt_key(slint::format!(
            "{kind}:{}:{}:{}",
            source.generation,
            approval.id().0,
            approval.decision_generation()
        ));
        self.view.set_backend_prompt_heading(heading.into());
        self.view.set_backend_prompt_context(slint::format!(
            "{}@{} › {} › {workspace}",
            source.target.endpoint.config.username,
            source.target.endpoint.config.address,
            source.target.session.name,
        ));
        self.view.set_backend_prompt_message(message.into());
        self.view.set_backend_prompt_affirm(affirm.into());
        self.view
            .set_backend_prompt_busy(prompts.deciding.is_some());
        self.view.set_backend_prompt_open(true);
    }

    fn decide_role(self: &Rc<Self>, approve: bool) {
        if self.prompts.borrow_mut().notice.take().is_some() {
            self.project_role_prompt();
            return;
        }
        let Some((source, approval)) = self
            .prompts
            .borrow()
            .next()
            .map(|(source, approval)| (source.clone(), approval.clone()))
        else {
            return;
        };
        if !self.accepts_prompt(&source) {
            return;
        }
        let (receipt, result) = oneshot::channel();
        let mut prompts = self.prompts.borrow_mut();
        if prompts.deciding.is_some() {
            return;
        }
        if source
            .decisions
            .try_send(Decision {
                approval: approval.clone(),
                access: source.access.clone(),
                approve,
                receipt,
            })
            .is_err()
        {
            prompts.notice =
                Some("This prompt is no longer available. Reconnect before trying again.".into());
            prompts
                .pending
                .retain(|pending| pending.source.generation != source.generation);
            drop(prompts);
            self.project_role_prompt();
            return;
        }
        prompts.deciding = Some((source.clone(), approval.clone()));
        self.view.set_backend_prompt_error("".into());
        let weak = Rc::downgrade(self);
        let receipt_task = slint::spawn_local(async move {
            let outcome = result
                .await
                .context("decision outcome is unconfirmed")
                .and_then(|result| result);
            let Some(owner) = weak.upgrade().filter(|owner| owner.accepts_prompt(&source)) else {
                return;
            };
            let mut prompts = owner.prompts.borrow_mut();
            if !prompts.deciding.as_ref().is_some_and(|(active, request)| {
                active.generation == source.generation && request == &approval
            }) {
                return;
            }
            prompts.deciding = None;
            if let Err(error) = outcome {
                prompts.notice = Some(format!(
                    "Decision unconfirmed: {error:#}. Reconnect to check the current state."
                ));
                prompts
                    .pending
                    .retain(|pending| pending.source.generation != source.generation);
            } else {
                prompts.pending.retain(|pending| {
                    !(pending.source.generation == source.generation
                        && pending.approval == approval)
                });
            }
            drop(prompts);
            owner.project_role_prompt();
        });
        match receipt_task {
            Ok(task) => prompts.receipt = Some(task),
            Err(error) => {
                prompts.deciding = None;
                prompts.pending.clear();
                prompts.notice = Some(format!(
                    "Decision outcome is unconfirmed: {error}. Reconnect before trying again."
                ));
            }
        }
        drop(prompts);
        self.project_role_prompt();
    }
}

fn prompt_line(value: &str) -> String {
    value
        .chars()
        .filter_map(|c| match c {
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => None,
            c if c.is_whitespace() => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

async fn watch_targets(
    mut desired: watch::Receiver<Vec<Target>>,
    events: mpsc::Sender<Event>,
) -> Result<()> {
    let mut tasks = tokio::task::JoinSet::new();
    let mut active: HashMap<u64, (Target, watch::Sender<bool>)> = HashMap::new();
    let mut generation = 0u64;
    loop {
        let targets = desired.borrow_and_update().clone();
        active.retain(|_, (target, stop)| {
            let retain = targets.iter().any(|candidate| candidate.live(target));
            if !retain {
                stop.send_replace(true);
            }
            retain
        });
        for target in targets {
            if active.values().any(|(old, _)| old.live(&target)) {
                continue;
            }
            generation = generation
                .checked_add(1)
                .context("approval source generation exhausted")?;
            let (stop, cancelled) = watch::channel(false);
            let (decisions, commands) = mpsc::channel(1);
            let source = Arc::new(Source {
                access: ConsentAccess::new(target.eligibility.clone()),
                target: target.clone(),
                generation,
                decisions,
            });
            let events = events.clone();
            active.insert(generation, (target, stop));
            tasks.spawn(async move {
                let (updates, mut inbox) = mpsc::channel(1);
                let endpoint = &source.target.endpoint;
                let mut watch = std::pin::pin!(watch_approvals(&endpoint.config, &endpoint.pin, &endpoint.identity, &source.target.session, cancelled, updates, commands));
                let error = loop {
                    tokio::select! {
                        biased;
                        result = &mut watch => break result.err().map(|error| format!("{error:#}")),
                        update = inbox.recv() => {
                            let Some(approvals) = update else { break Some("approval stream closed".into()) };
                            if events.send(Event::Snapshot { source: source.clone(), approvals }).await.is_err() { return; }
                        }
                    }
                };
                let _ = events.send(Event::Ended { source: source.clone(), error }).await;
            });
        }
        tokio::select! {
            biased;
            _ = events.closed() => return Ok(()),
            result = desired.changed() => { if result.is_err() { return Ok(()); } }
            result = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Err(error)) = result { return Err(error.into()); }
            }
        }
    }
}

#[cfg(test)]
mod tests;
