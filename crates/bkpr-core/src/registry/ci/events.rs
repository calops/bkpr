//! Records forge transitions and agent troubles in the workspaces that observed them.
//!
//! Runs on the CI worker, never on input, render or registry paths. Undelivered events
//! are retained in memory only: a daemon crash before commit loses them, and the next
//! run starts from a new baseline rather than claiming they were recorded.
use super::super::notification_capture::AgentTrouble;
use super::transitions::{RequestKey, Target, Transition, escape};
use super::*;
use crate::channels::{EventRoutes, NewEvent};
use bkpr_protocol::channels::{EVENT_AGENT_BLOCKED, EVENT_AGENT_FAILED};
use bkpr_protocol::roles::RoleGrant;
use std::sync::{MutexGuard, PoisonError};

const MAX_QUEUED: usize = 256;
const MAX_ATTEMPTS: u32 = 8;
/// Longest one turn waits for the channel store before returning to provider work.
const TURN_BUDGET: Duration = Duration::from_secs(2);

/// One event with its own retry schedule, so newer ones neither delay nor exhaust it.
#[derive(Clone)]
struct Queued {
    transition: Arc<Transition>,
    /// Every request this event was observed for. A check can belong to several, or be
    /// seen without one from another checkout.
    requests: Vec<RequestKey>,
    /// Launch whose own report this is. It concerns the Coordinator, unless that's the
    /// launch itself.
    reporter: Option<String>,
    /// Directories whose credentials read this evidence.
    origins: BTreeSet<PathBuf>,
    attempts: u32,
    due: Instant,
}

/// Orders forge credential changes against commits of evidence they invalidate.
pub(super) struct AuthFence {
    changed: AtomicBool,
    commit: Mutex<()>,
}

impl AuthFence {
    pub(super) fn new(changed: bool) -> Self {
        Self {
            changed: AtomicBool::new(changed),
            commit: Mutex::new(()),
        }
    }

    pub(super) fn changed(&self) -> bool {
        self.changed.load(Ordering::Acquire)
    }

    /// Consume a reported change.
    pub(super) fn take(&self) -> bool {
        self.changed.swap(false, Ordering::AcqRel)
    }

    /// Report a change. Waits for an admitted commit to finish publishing.
    pub(super) fn invalidate(&self) {
        let _commit = self.commit.lock().unwrap_or_else(PoisonError::into_inner);
        self.changed.store(true, Ordering::Release);
    }

    /// Admit one commit unless a change was reported. None is reported while it's held.
    pub(super) fn admit(&self) -> Result<MutexGuard<'_, ()>> {
        let commit = self.commit.lock().unwrap_or_else(PoisonError::into_inner);
        ensure!(
            !self.changed(),
            "forge credentials changed before publication"
        );
        Ok(commit)
    }
}

/// Bounded per-workspace events awaiting a durable commit.
#[derive(Default)]
pub(super) struct Outbox(BTreeMap<String, Vec<Queued>>);

impl Inner {
    /// Hand an agent's report to the event worker without waiting for channel storage.
    pub(in crate::registry) fn queue_agent_trouble(&self, trouble: AgentTrouble) {
        let mut troubles = self.agent_troubles.lock().unwrap();
        if troubles.len() < MAX_QUEUED {
            troubles.push(trouble);
        } else {
            crate::diagnostics::record("agent.events", None, "queue full");
        }
        drop(troubles);
        let _ = self.ci_wake.try_send(());
    }
}

fn agent_trouble(trouble: &AgentTrouble) -> NewEvent {
    let (kind, verb) = if trouble.failed {
        (EVENT_AGENT_FAILED, "failed")
    } else {
        (EVENT_AGENT_BLOCKED, "blocked")
    };
    let reason = match trouble.kind.as_deref() {
        Some("permission") => "\n\nWaiting for a permission",
        Some("question") => "\n\nWaiting for an answer",
        Some("auth") => "\n\nWaiting for authentication",
        _ => "",
    };
    NewEvent {
        kind,
        id: format!("{kind}:{}:{}", trouble.launch_id, trouble.observed_at_ms),
        url: None,
        text: format!("**Agent {verb}:** {}{reason}", escape(&trouble.agent_name)),
    }
}

impl Outbox {
    /// Drop evidence read with forge credentials that changed.
    pub(super) fn retire_auth(&mut self) {
        self.0.retain(|_, queue| {
            queue.retain(|queued| queued.reporter.is_some());
            !queue.is_empty()
        });
    }

    fn push_trouble(&mut self, trouble: AgentTrouble) {
        let queue = self.0.entry(trouble.workspace_id.clone()).or_default();
        if queue.len() < MAX_QUEUED {
            queue.push(Queued {
                transition: Arc::new(Transition {
                    request: None,
                    event: agent_trouble(&trouble),
                }),
                requests: Vec::new(),
                reporter: Some(trouble.launch_id),
                origins: BTreeSet::new(),
                attempts: 0,
                due: Instant::now(),
            });
        } else {
            crate::diagnostics::record("agent.events", None, "queue full");
        }
    }

    pub(super) fn due(&self) -> Option<Instant> {
        self.0.values().flatten().map(|queued| queued.due).min()
    }

    /// Directories whose credentials must stay watched while their evidence is queued.
    pub(super) fn origins(&self) -> impl Iterator<Item = &PathBuf> {
        self.0.values().flatten().flat_map(|queued| &queued.origins)
    }

    /// Queue one event per identity, since a workspace records each only once: a copy
    /// that wakes nobody must not be recorded ahead of one that does.
    fn push(&mut self, workspace: String, origin: &Path, transition: Arc<Transition>) {
        let queue = self.0.entry(workspace).or_default();
        if let Some(queued) = queue
            .iter_mut()
            .find(|queued| queued.transition.event.id == transition.event.id)
        {
            queued.origins.insert(origin.to_owned());
            if let Some(request) = &transition.request
                && !queued.requests.iter().any(|known| known.matches(request))
            {
                queued.requests.push(request.clone());
                if queued.transition.request.is_none() {
                    // This copy also describes the request.
                    queued.transition = transition;
                }
                queued.attempts = 0;
                queued.due = Instant::now();
            }
        } else if queue.len() < MAX_QUEUED {
            queue.push(Queued {
                requests: transition.request.iter().cloned().collect(),
                reporter: None,
                origins: BTreeSet::from([origin.to_owned()]),
                transition,
                attempts: 0,
                due: Instant::now(),
            });
        } else {
            crate::diagnostics::record("ci.events", None, "queue full");
        }
    }
}

impl Binding {
    /// The pane still shows the checkout and branch this source was discovered from, and
    /// that discovery succeeded. A newer local commit doesn't untie an agent from its
    /// pull request.
    fn verifies(&self, pane: &PaneInfo, inputs: &BTreeMap<PathBuf, u64>) -> bool {
        self.live
            && self.error.is_none()
            && !self.project_error
            && pane.status == PaneStatus::Running
            && project::effective_cwd(pane) == self.identity.cwd
            && inputs.get(&self.identity.cwd).copied().unwrap_or(0) == self.identity.metadata
            && pane
                .project
                .as_ref()
                .filter(|project| {
                    project.cwd == self.identity.cwd
                        && project.error.is_none()
                        && project.state != ProjectState::NotRepository
                })
                .and_then(|project| project.repository.as_ref())
                .is_some_and(|repository| {
                    repository.root == self.identity.root
                        && repository.branch == self.identity.branch
                })
    }
}

/// Whether each observed source is current, and for which workspaces.
pub(super) type Settled = Vec<(CiSource, Option<BTreeSet<String>>)>;

impl Worker {
    /// Decide which provider results may move their baselines.
    ///
    /// Must run under the locks that publish the matching snapshots: a published final
    /// result is not fetched again, so its transition can't wait for a later decision.
    /// A result from a retired source leaves the baseline alone for the next fetch.
    pub(super) fn settle_observations(
        &self,
        state: &State,
        inputs: &BTreeMap<PathBuf, u64>,
    ) -> Settled {
        let mut settled = Vec::new();
        let observed: Vec<_> = self.monitor.observed_sources().cloned().collect();
        if !observed.is_empty() {
            let verified: Vec<_> = state
                .record
                .registry
                .panes
                .iter()
                .filter_map(|pane| {
                    let binding = self.bindings.get(&pane.id)?;
                    let source = binding.source.as_ref()?;
                    binding
                        .verifies(pane, inputs)
                        .then_some((pane, binding, source))
                })
                .collect();
            for source in observed {
                let current = verified.iter().any(|(pane, binding, bound)| {
                    **bound == source
                        && pane
                            .project
                            .as_ref()
                            .and_then(|project| project.repository.as_ref())
                            .is_some_and(|repository| {
                                repository.head_sha.as_deref()
                                    == Some(binding.identity.head.as_str())
                            })
                });
                if current {
                    let target = Target::of(&source);
                    let workspaces: BTreeSet<_> = verified
                        .iter()
                        .filter(|(_, _, bound)| target.observes(bound))
                        .filter_map(|(pane, _, _)| pane.workspace_id.clone())
                        .collect();
                    settled.push((source, Some(workspaces)));
                } else if !self.bindings.values().any(|binding| {
                    binding.error.is_none() && binding.source.as_ref() == Some(&source)
                }) {
                    // Recovered discovery fetches again.
                    settled.push((source, None));
                }
                // Otherwise the pane is changing: decide after it has been synchronized.
            }
        }
        settled
    }

    /// Compare accepted results and queue what changed for the workspaces showing it.
    pub(super) fn queue_transitions(&mut self, settled: Settled) {
        for (source, workspaces) in settled {
            let transitions = self.monitor.settle(&source, workspaces.is_some());
            for transition in transitions.into_iter().map(Arc::new) {
                for workspace in workspaces.iter().flatten() {
                    self.outbox
                        .push(workspace.clone(), &source.cwd, Arc::clone(&transition));
                }
            }
        }
    }

    pub(super) fn publish_events(&mut self, inner: &Arc<Inner>) {
        for trouble in std::mem::take(&mut *inner.agent_troubles.lock().unwrap()) {
            self.outbox.push_trouble(trouble);
        }
        // Changed credentials either retire this queue or prove unrelated on the next turn.
        if self.auth.changed() {
            return;
        }
        let now = Instant::now();
        let due: Vec<_> = self
            .outbox
            .0
            .iter()
            .filter(|(_, queue)| queue.iter().any(|queued| queued.due <= now))
            .map(|(workspace, _)| workspace.clone())
            .collect();
        for workspace in due {
            if now.elapsed() >= TURN_BUDGET {
                break;
            }
            let queue = self.outbox.0.remove(&workspace).expect("due queue");
            let (mut batch, mut queue): (Vec<_>, Vec<_>) =
                queue.into_iter().partition(|queued| queued.due <= now);
            match self.commit_events(inner, &workspace, &batch, now + TURN_BUDGET) {
                Ok(deferred) => {
                    let mut index = 0;
                    batch.retain(|_| {
                        index += 1;
                        deferred.contains(&(index - 1))
                    });
                }
                Err(_) if self.auth.changed() => {
                    // Interrupted rather than failed, so it costs no attempt.
                    queue.append(&mut batch);
                    self.outbox.0.insert(workspace, queue);
                    break;
                }
                Err(_) => {}
            }
            let retry = Instant::now();
            for queued in &mut batch {
                queued.attempts += 1;
                queued.due = retry + Duration::from_secs(1 << queued.attempts);
            }
            let failed = batch.len();
            batch.retain(|queued| queued.attempts < MAX_ATTEMPTS);
            if batch.len() < failed {
                crate::diagnostics::record("ci.events", None, "dropped after repeated failures");
            }
            queue.append(&mut batch);
            if !queue.is_empty() {
                self.outbox.0.insert(workspace, queue);
            }
        }
    }

    /// Returns the indexes still to be recorded.
    fn commit_events(
        &self,
        inner: &Arc<Inner>,
        workspace: &str,
        queued: &[Queued],
        deadline: Instant,
    ) -> Result<Vec<usize>> {
        let registry = Registry {
            inner: Arc::clone(inner),
            fresh: false,
            lifecycle_owner: false,
        };
        let tracks = self.monitor.tracks();
        // One pane scan serves the whole batch, however many jobs failed.
        let recipients = |indexes: &[usize], coordinator: Option<&RoleGrant>| {
            let mut requests: Vec<&RequestKey> = Vec::new();
            let wanted: Vec<_> = indexes
                .iter()
                .map(|index| {
                    let positions = queued[*index].requests.iter().map(|request| {
                        requests
                            .iter()
                            .position(|known| known.matches(request))
                            .unwrap_or_else(|| {
                                requests.push(request);
                                requests.len() - 1
                            })
                    });
                    positions.collect::<Vec<_>>()
                })
                .collect();
            let mut groups = vec![Vec::new(); requests.len()];
            if !requests.is_empty() {
                // Only the request a checkout is tied to now counts: a reused branch
                // doesn't inherit the events of the request it replaced.
                for (request, agent) in registry.channel_agents_in(workspace, &|pane| {
                    let binding = self.bindings.get(&pane.id)?;
                    let current = tracks.request(binding.source.as_ref()?)?;
                    let request = requests.iter().position(|known| known.matches(current))?;
                    binding
                        .verifies(pane, &inner.ci_inputs.lock().unwrap())
                        .then_some(request)
                })? {
                    groups[request].push(agent);
                }
            }
            let coordinator = match coordinator {
                Some(grant)
                    if indexes
                        .iter()
                        .any(|index| queued[*index].reporter.is_some()) =>
                {
                    registry
                        .channel_agents_in(workspace, &|pane| {
                            let managed = pane.harness.as_ref()?.managed.as_ref()?;
                            (managed.launch_id == grant.holder.launch_id).then_some(0)
                        })?
                        .pop()
                        .map(|(_, agent)| agent)
                }
                _ => None,
            };
            Ok(wanted
                .into_iter()
                .zip(indexes)
                .map(|(wanted, index)| {
                    let coordinator = coordinator.iter().filter(|agent| {
                        queued[*index]
                            .reporter
                            .as_ref()
                            .is_some_and(|reporter| agent.launch_id.as_ref() != Some(reporter))
                    });
                    // An agent is tied to one request, so groups never overlap.
                    wanted
                        .into_iter()
                        .flat_map(|group| &groups[group])
                        .chain(coordinator)
                        .cloned()
                        .collect()
                })
                .collect())
        };
        let events: Vec<_> = queued.iter().map(|item| &item.transition.event).collect();
        let stopped = || self.cancel.load(Ordering::Acquire) || self.auth.changed();
        inner.channels.publish_events(
            workspace,
            &events,
            &|| stopped() || Instant::now() >= deadline,
            &|id| workspace_exists(&inner.state.lock().unwrap(), id),
            &EventRoutes {
                recipients: &recipients,
                binding_live: &|launch, binding| registry.channel_binding_live(launch, binding),
                fence: &|workspace, bindings| registry.fence_user_mentions(workspace, bindings),
                commit: &|| {
                    #[cfg(test)]
                    if let Some(before_commit) = &self.before_commit {
                        before_commit();
                    }
                    self.auth.admit()
                },
                publish: &|wakes| inner.agents.publish_channel_work(wakes),
            },
        )
    }
}

#[cfg(test)]
impl Outbox {
    pub(super) fn retry_now(&mut self) {
        for queued in self.0.values_mut().flatten() {
            queued.due = Instant::now();
        }
    }

    pub(super) fn attempts(&self, workspace: &str) -> Vec<u32> {
        self.0[workspace]
            .iter()
            .map(|queued| queued.attempts)
            .collect()
    }

    pub(super) fn requests(&self, workspace: &str) -> Vec<Vec<u64>> {
        self.0[workspace]
            .iter()
            .map(|queued| queued.requests.iter().map(RequestKey::number).collect())
            .collect()
    }

    pub(super) fn queue_for_test(&mut self, workspace: &str, transition: Transition) {
        self.push(workspace.to_owned(), Path::new("/"), Arc::new(transition));
    }
}
