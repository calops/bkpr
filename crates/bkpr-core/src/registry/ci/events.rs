//! Records forge transitions in the workspaces that observed them.
//!
//! Runs on the CI worker, never on input, render or registry paths. Undelivered events
//! are retained in memory only: a daemon crash before commit loses them, and the next
//! run starts from a new baseline rather than claiming they were recorded.
use super::transitions::{RequestKey, Target, Transition};
use super::*;
use crate::channels::EventRoutes;

const MAX_QUEUED: usize = 256;
const MAX_ATTEMPTS: u32 = 8;
/// Longest one turn waits for the channel store before returning to provider work.
const TURN_BUDGET: Duration = Duration::from_secs(2);

struct Queue {
    /// Each event with its own failed attempts, so a new one gets a full retry budget.
    transitions: Vec<(Arc<Transition>, u32)>,
    due: Instant,
}

/// Bounded per-workspace events awaiting a durable commit.
#[derive(Default)]
pub(super) struct Outbox(BTreeMap<String, Queue>);

impl Outbox {
    pub(super) fn due(&self) -> Option<Instant> {
        self.0.values().map(|queue| queue.due).min()
    }

    fn push(&mut self, workspace: String, transition: Arc<Transition>) {
        let queue = self.0.entry(workspace).or_insert_with(|| Queue {
            transitions: Vec::new(),
            due: Instant::now(),
        });
        if queue.transitions.len() < MAX_QUEUED {
            queue.transitions.push((transition, 0));
            queue.due = Instant::now();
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

impl Worker {
    /// Compare provider results whose exact source is still current, and queue what
    /// changed for the workspaces showing it.
    ///
    /// A result from a retired source leaves the baseline alone, so the next fetch still
    /// sees the change.
    pub(super) fn accept_observations(&mut self, inner: &Inner) {
        let observed: Vec<_> = self.monitor.observed_sources().cloned().collect();
        if observed.is_empty() {
            return;
        }
        let mut settled = Vec::new();
        {
            let state = inner.state.lock().unwrap();
            if state.closing || self.auth_dirty.load(Ordering::Acquire) {
                return;
            }
            let inputs = inner.ci_inputs.lock().unwrap();
            let verified: Vec<_> = state
                .record
                .registry
                .panes
                .iter()
                .filter_map(|pane| {
                    let binding = self.bindings.get(&pane.id)?;
                    let source = binding.source.as_ref()?;
                    binding
                        .verifies(pane, &inputs)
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
        for (source, workspaces) in settled {
            let transitions = self.monitor.settle(&source, workspaces.is_some());
            for transition in transitions.into_iter().map(Arc::new) {
                for workspace in workspaces.iter().flatten() {
                    self.outbox.push(workspace.clone(), Arc::clone(&transition));
                }
            }
        }
    }

    pub(super) fn publish_events(&mut self, inner: &Arc<Inner>) {
        // Changed credentials either retire this queue or prove unrelated on the next turn.
        if self.auth_dirty.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        let due: Vec<_> = self
            .outbox
            .0
            .iter()
            .filter(|(_, queue)| queue.due <= now)
            .map(|(workspace, _)| workspace.clone())
            .collect();
        for workspace in due {
            if now.elapsed() >= TURN_BUDGET {
                break;
            }
            let mut queue = self.outbox.0.remove(&workspace).expect("due queue");
            match self.commit_events(inner, &workspace, &queue.transitions, now + TURN_BUDGET) {
                Ok(deferred) => {
                    let mut index = 0;
                    queue.transitions.retain(|_| {
                        index += 1;
                        deferred.contains(&(index - 1))
                    });
                }
                Err(_) if self.auth_dirty.load(Ordering::Acquire) => {
                    // Interrupted rather than failed, so it costs no attempt.
                    self.outbox.0.insert(workspace, queue);
                    break;
                }
                Err(_) => {}
            }
            for (_, attempts) in &mut queue.transitions {
                *attempts += 1;
            }
            let queued = queue.transitions.len();
            queue
                .transitions
                .retain(|(_, attempts)| *attempts < MAX_ATTEMPTS);
            if queue.transitions.len() < queued {
                crate::diagnostics::record("ci.events", None, "dropped after repeated failures");
            }
            if let Some(attempts) = queue
                .transitions
                .iter()
                .map(|(_, attempts)| *attempts)
                .min()
            {
                queue.due = Instant::now() + Duration::from_secs(1 << attempts);
                self.outbox.0.insert(workspace, queue);
            }
        }
    }

    /// Returns the indexes still to be recorded.
    fn commit_events(
        &self,
        inner: &Arc<Inner>,
        workspace: &str,
        transitions: &[(Arc<Transition>, u32)],
        deadline: Instant,
    ) -> Result<Vec<usize>> {
        let registry = Registry {
            inner: Arc::clone(inner),
            fresh: false,
            lifecycle_owner: false,
        };
        let tracks = self.monitor.tracks();
        // One pane scan serves the whole batch, however many jobs failed.
        let recipients = |indexes: &[usize]| {
            let mut requests: Vec<&RequestKey> = Vec::new();
            let wanted: Vec<_> = indexes
                .iter()
                .map(|index| {
                    let request = transitions[*index].0.request.as_ref()?;
                    Some(
                        requests
                            .iter()
                            .position(|known| known.matches(request))
                            .unwrap_or_else(|| {
                                requests.push(request);
                                requests.len() - 1
                            }),
                    )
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
            Ok(wanted
                .into_iter()
                .map(|group| group.map_or_else(Vec::new, |group| groups[group].clone()))
                .collect())
        };
        let events: Vec<_> = transitions.iter().map(|(item, _)| &item.event).collect();
        let stopped =
            || self.cancel.load(Ordering::Acquire) || self.auth_dirty.load(Ordering::Acquire);
        inner.channels.publish_events(
            workspace,
            &events,
            &|| stopped() || Instant::now() >= deadline,
            &|id| workspace_exists(&inner.state.lock().unwrap(), id),
            &EventRoutes {
                recipients: &recipients,
                binding_live: &|launch, binding| registry.channel_binding_live(launch, binding),
                fence: &|workspace, bindings| {
                    let guard = registry.fence_user_mentions(workspace, bindings)?;
                    // Last check before commit: the evidence may belong to another account.
                    ensure!(!stopped(), "forge credentials changed before publication");
                    Ok(guard)
                },
                publish: &|wakes| inner.agents.publish_channel_work(wakes),
            },
        )
    }
}

#[cfg(test)]
impl Outbox {
    pub(super) fn retry_now(&mut self) {
        for queue in self.0.values_mut() {
            queue.due = Instant::now();
        }
    }

    pub(super) fn queue_for_test(&mut self, workspace: &str, transition: Transition) {
        self.push(workspace.to_owned(), Arc::new(transition));
    }
}
