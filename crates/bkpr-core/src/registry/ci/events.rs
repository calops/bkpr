//! Records forge transitions in the workspaces that observed them.
//!
//! Runs on the CI worker, never on input, render or registry paths. Undelivered events
//! are retained in memory only: a daemon crash before commit loses them, and the next
//! run starts from a new baseline rather than claiming they were recorded.
use super::transitions::Transition;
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
    /// The pane still shows the checkout and branch this source was discovered from.
    /// A newer local commit doesn't untie an agent from its pull request.
    fn describes(&self, pane: &PaneInfo) -> bool {
        pane.status == PaneStatus::Running
            && project::effective_cwd(pane) == self.identity.cwd
            && pane
                .project
                .as_ref()
                .filter(|project| project.cwd == self.identity.cwd)
                .and_then(|project| project.repository.as_ref())
                .is_some_and(|repository| {
                    repository.root == self.identity.root
                        && repository.branch == self.identity.branch
                })
    }
}

impl Worker {
    pub(super) fn publish_events(&mut self, inner: &Arc<Inner>) {
        for transition in self.monitor.take_transitions() {
            let transition = Arc::new(transition);
            for workspace in self.observing_workspaces(inner, &transition) {
                self.outbox.push(workspace, Arc::clone(&transition));
            }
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
            if self
                .commit_events(inner, &workspace, &queue.transitions, now + TURN_BUDGET)
                .is_ok()
            {
                continue;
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

    fn observing_workspaces(&self, inner: &Inner, transition: &Transition) -> BTreeSet<String> {
        let state = inner.state.lock().unwrap();
        state
            .record
            .registry
            .panes
            .iter()
            .filter(|pane| {
                self.bindings.get(&pane.id).is_some_and(|binding| {
                    binding
                        .source
                        .as_ref()
                        .is_some_and(|source| transition.target.observes(source))
                        && binding.describes(pane)
                })
            })
            .filter_map(|pane| pane.workspace_id.clone())
            .collect()
    }

    fn commit_events(
        &self,
        inner: &Arc<Inner>,
        workspace: &str,
        transitions: &[(Arc<Transition>, u32)],
        deadline: Instant,
    ) -> Result<()> {
        let registry = Registry {
            inner: Arc::clone(inner),
            fresh: false,
            lifecycle_owner: false,
        };
        let recipients = |index: usize| {
            let transition = &transitions[index].0;
            let Some(request) = &transition.request else {
                return Ok(Vec::new());
            };
            registry.channel_agents_in(workspace, &|pane| {
                self.bindings.get(&pane.id).is_some_and(|binding| {
                    binding.source.as_ref().is_some_and(|source| {
                        transition.target.observes(source)
                            || self.monitor.tracks().tied_to(source, request)
                    }) && binding.describes(pane)
                })
            })
        };
        let events: Vec<_> = transitions.iter().map(|(item, _)| &item.event).collect();
        inner.channels.publish_events(
            workspace,
            &events,
            &|| self.cancel.load(Ordering::Acquire) || Instant::now() >= deadline,
            &|id| workspace_exists(&inner.state.lock().unwrap(), id),
            &EventRoutes {
                recipients: &recipients,
                binding_live: &|launch, binding| registry.channel_binding_live(launch, binding),
                fence: &|workspace, bindings| registry.fence_user_mentions(workspace, bindings),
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
