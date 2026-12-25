mod curation;
pub(super) mod events;

use super::*;
use bkpr_protocol::usage::*;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

const MAX_SOURCES: usize = 128;
const MAX_STORED_BYTES: usize = 512 * 1024;
const MAX_WAITERS: usize = 32;

/// Bounded, volatile session observations with revision-based subscriptions.
pub(crate) struct Service {
    instance_id: String,
    state: Mutex<State>,
    changed: Condvar,
    waiters: Semaphore,
}

/// Retryable refusal to wait for this usage service's next revision.
#[derive(Debug)]
pub(crate) struct WaitBusy(
    /// Usage service incarnation whose waiting capacity is full.
    pub(crate) String,
);
impl std::fmt::Display for WaitBusy {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("usage observation waiting capacity reached")
    }
}
impl std::error::Error for WaitBusy {}

/// Validated report with its serialized storage charge.
pub(crate) struct Prepared {
    source: Arc<UsageSource>,
    bytes: usize,
}
struct State {
    revision: u64,
    sources: BTreeMap<String, (Arc<UsageSource>, usize)>,
    bytes: usize,
    captured: Option<Arc<Revision>>,
    /// Reports of launches that exited since [`Service::take_exited`], in that order, if
    /// that can show the reading of another launch. Only a launch that
    /// published can be here, and publishing takes them first.
    exited: Vec<Arc<UsageSource>>,
}

/// Replaced observations that can be dropped after releasing launch authority.
#[derive(Debug)]
pub(crate) struct Replaced {
    _source: Option<(Arc<UsageSource>, usize)>,
    _revision: Option<Arc<Revision>>,
}

#[derive(Debug)]
pub(crate) struct Revision {
    sources: Arc<[Arc<UsageSource>]>,
    summaries: OnceLock<curation::Summaries>,
    curated: OnceLock<UsageView>,
}
impl Revision {
    fn summaries(&self) -> &curation::Summaries {
        self.summaries
            .get_or_init(|| curation::summarize(&self.sources))
    }

    /// The same one before these launches exited.
    fn with(&self, exited: &[Arc<UsageSource>]) -> Arc<Self> {
        let mut sources: Vec<_> = self.sources.iter().chain(exited).cloned().collect();
        sources.sort_by(|left, right| left.launch_id.cmp(&right.launch_id));
        Arc::new(Self {
            sources: sources.into(),
            summaries: OnceLock::new(),
            curated: OnceLock::new(),
        })
    }
}
impl Replaced {
    /// Previous report of the same launch.
    pub(crate) fn source(&self) -> Option<Arc<UsageSource>> {
        self._source.as_ref().map(|(source, _)| Arc::clone(source))
    }
}
impl Default for Service {
    fn default() -> Self {
        Self {
            instance_id: uuid::Uuid::new_v4().to_string(),
            state: Mutex::new(State {
                revision: 1,
                sources: BTreeMap::new(),
                bytes: 0,
                captured: None,
                exited: Vec::new(),
            }),
            changed: Condvar::new(),
            waiters: Semaphore::new(MAX_WAITERS),
        }
    }
}
impl State {
    fn capture(&mut self) -> Arc<Revision> {
        let sources = &self.sources;
        let captured = self.captured.get_or_insert_with(|| {
            Arc::new(Revision {
                sources: sources
                    .values()
                    .map(|(source, _)| Arc::clone(source))
                    .collect(),
                summaries: OnceLock::new(),
                curated: OnceLock::new(),
            })
        });
        Arc::clone(captured)
    }
}
impl Prepared {
    pub(crate) fn source(&self) -> Arc<UsageSource> {
        Arc::clone(&self.source)
    }
}
impl Service {
    /// Test the latest report of a launch, false without one.
    pub(super) fn reports(&self, launch_id: &str, test: impl FnOnce(&UsageSource) -> bool) -> bool {
        let state = self.state.lock().unwrap();
        let source = state.sources.get(launch_id);
        source.is_some_and(|(source, _)| test(source))
    }

    /// Validate and measure outside capture authority locks.
    pub(crate) fn prepare(source: UsageSource) -> Result<Prepared> {
        source.report.validate()?;
        struct Count(usize);
        impl std::io::Write for Count {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0 += b.len();
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut count = Count(0);
        serde_json::to_writer(&mut count, &source)?;
        Ok(Prepared {
            source: Arc::new(source),
            bytes: count.0,
        })
    }

    /// Publish under the caller's current launch authority barrier.
    pub(crate) fn publish(&self, prepared: Prepared) -> Result<Replaced> {
        let Prepared {
            source,
            bytes: source_bytes,
        } = prepared;
        ensure!(
            source_bytes <= MAX_STORED_BYTES,
            "usage report exceeds session capacity"
        );
        let mut state = self.state.lock().unwrap();
        let old = state.sources.get(&source.launch_id);
        if let Some((previous, _)) = old {
            ensure!(
                source.report.sequence > previous.report.sequence,
                "stale usage report sequence"
            );
        }
        let bytes = state.bytes - old.map_or(0, |(_, bytes)| *bytes) + source_bytes;
        ensure!(
            bytes <= MAX_STORED_BYTES && (old.is_some() || state.sources.len() < MAX_SOURCES),
            "session usage observation capacity exhausted"
        );
        state.bytes = bytes;
        let old = state
            .sources
            .insert(source.launch_id.clone(), (source, source_bytes));
        let captured = self.advance(&mut state);
        Ok(Replaced {
            _source: old,
            _revision: captured,
        })
    }

    fn advance(&self, state: &mut State) -> Option<Arc<Revision>> {
        state.revision += 1;
        self.changed.notify_all();
        state.captured.take()
    }

    /// Reports withdrawn since the last call, with the revision that doesn't have them.
    /// Take them before publishing, so usage events see what they revealed in order.
    pub(super) fn take_exited(&self) -> Option<(Arc<Revision>, Vec<Arc<UsageSource>>)> {
        let mut state = self.state.lock().unwrap();
        if state.exited.is_empty() {
            return None;
        }
        let exited = std::mem::take(&mut state.exited);
        Some((state.capture(), exited))
    }

    /// Withdraw this launch's observations and wake subscribers if it had reported.
    pub(crate) fn retire(&self, launch_id: &str) {
        let mut state = self.state.lock().unwrap();
        if let Some((source, bytes)) = state.sources.remove(launch_id) {
            state.bytes -= bytes;
            let captured = self.advance(&mut state);
            let shown = events::shares_a_row(&source);
            if shown {
                state.exited.push(Arc::clone(&source));
            }
            drop(state);
            drop((source, captured));
        }
    }

    fn baseline(
        &self,
        after: Option<UsageCursor>,
        wait_ms: u32,
        connected: &dyn Fn() -> bool,
    ) -> Result<(u64, Option<Arc<Revision>>)> {
        ensure!(wait_ms <= MAX_WAIT_MS, "usage wait exceeds limit");
        let deadline = Instant::now() + Duration::from_millis(u64::from(wait_ms));
        let unchanged = |state: &State| {
            after.as_ref().is_some_and(|cursor| {
                cursor.instance_id == self.instance_id && cursor.revision == state.revision
            })
        };
        let mut state = self.state.lock().unwrap();
        let mut admission = None;
        while unchanged(&state) && Instant::now() < deadline {
            drop(state);
            ensure!(connected(), "usage observer disconnected");
            state = self.state.lock().unwrap();
            if !unchanged(&state) || Instant::now() >= deadline {
                break;
            }
            if admission.is_none() {
                admission = Some(
                    self.waiters
                        .try_acquire()
                        .map_err(|_| WaitBusy(self.instance_id.clone()))?,
                );
            }
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(100));
            state = self.changed.wait_timeout(state, wait).unwrap().0;
        }
        drop(admission);
        let revision = state.revision;
        if unchanged(&state) {
            return Ok((revision, None));
        }
        Ok((revision, Some(state.capture())))
    }

    /// Current sources, whose grouping is shared with subscribers of the same revision.
    pub(super) fn revision(&self) -> Arc<Revision> {
        self.state.lock().unwrap().capture()
    }

    fn curated<'a>(&self, revision: u64, snapshot: &'a Revision) -> &'a UsageView {
        snapshot.curated.get_or_init(|| {
            curation::project(
                self.instance_id.clone(),
                revision,
                Arc::clone(&snapshot.sources),
                snapshot.summaries(),
            )
        })
    }

    #[cfg(test)]
    fn snapshot(
        &self,
        after: Option<UsageCursor>,
        wait_ms: u32,
        connected: &dyn Fn() -> bool,
    ) -> Result<UsageView> {
        let (revision, baseline) = self.baseline(after, wait_ms, connected)?;
        Ok(if let Some(baseline) = baseline {
            self.curated(revision, &baseline).clone()
        } else {
            UsageView {
                instance_id: self.instance_id.clone(),
                revision,
                ..UsageView::default()
            }
        })
    }
}
impl super::Inner {
    /// Compare the Summary groups of each accepted revision, in publication order and
    /// without holding a lock that reports or panes need while grouping.
    pub(super) fn compare_usage_rows(&self) {
        #[cfg(test)]
        self.on_row_compare(false);
        let _order = self.usage_rows.lock().unwrap();
        {
            let captures = self.captures.lock().unwrap();
            let exited = captures.usage.take_exited();
            self.usage_events.lock().unwrap().queue_exited(exited);
        }
        loop {
            let update = self.usage_events.lock().unwrap().next_update();
            let Some(update) = update else {
                return;
            };
            #[cfg(test)]
            self.on_row_compare(true);
            let workspaces = {
                let state = self.state.lock().unwrap();
                let panes = state.record.registry.panes.iter();
                panes
                    .filter_map(|pane| Some((pane.id.clone(), pane.workspace_id.clone()?)))
                    .collect()
            };
            for step in update.steps() {
                let rows = step.rows(&workspaces);
                self.usage_events.lock().unwrap().observe_rows(&rows);
            }
        }
    }

    #[cfg(test)]
    fn on_row_compare(&self, taken: bool) {
        let hook = self.during_row_compare.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(taken);
        }
    }
}

impl Registry {
    /// Read or wait for a usage revision without holding registry locks.
    pub(crate) fn request_usage(
        &self,
        after: Option<UsageCursor>,
        wait_ms: u32,
        curated: bool,
        connected: &dyn Fn() -> bool,
    ) -> Result<Payload> {
        let service = Arc::clone(&self.inner.captures.lock().unwrap().usage);
        let (revision, baseline) = service.baseline(after, wait_ms, connected)?;
        let value = if curated {
            if let Some(baseline) = baseline {
                serde_json::to_value(service.curated(revision, &baseline))?
            } else {
                serde_json::to_value(UsageView {
                    instance_id: service.instance_id.clone(),
                    revision,
                    ..UsageView::default()
                })?
            }
        } else {
            legacy_reply(
                &service.instance_id,
                revision,
                baseline.as_ref().map_or(&[], |baseline| &baseline.sources),
            )
        };
        Ok(Payload::Control(value))
    }
}

fn legacy_reply(
    instance_id: &str,
    revision: u64,
    sources: &[Arc<UsageSource>],
) -> serde_json::Value {
    serde_json::json!({ "instance_id": instance_id, "revision": revision, "sources": sources })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observation(id: &str, sequence: u64) -> UsageSource {
        UsageSource {
            launch_id: id.into(),
            pane_id: format!("pane-{id}"),
            harness: HarnessKind::Codex,
            observed_at_ms: sequence,
            live: true,
            report: UsageReport {
                sequence,
                accounts: vec![AccountUsage {
                    account: UsageAccount {
                        provider_id: "provider".into(),
                        provider_name: "Provider".into(),
                        account_id: None,
                        account_label: None,
                        local_id: None,
                    },
                    observed_at_ms: 10,
                    observation: UsageObservation::Unavailable {
                        reason: "Native quota unavailable".into(),
                    },
                }],
                active: vec![],
                version_requirement: None,
            },
        }
    }

    #[test]
    fn ordered_reports_retire_independently_and_preserve_observation_age() {
        let service = Service::default();
        service
            .publish(Service::prepare(observation("a", 1)).unwrap())
            .unwrap();
        service
            .publish(Service::prepare(observation("b", 1)).unwrap())
            .unwrap();
        let before = service.snapshot(None, 0, &|| true).unwrap();
        assert!(
            service
                .publish(Service::prepare(observation("a", 1)).unwrap())
                .is_err()
        );
        assert_eq!(service.snapshot(None, 0, &|| true).unwrap(), before);
        service.retire("a");
        let after = service
            .snapshot(Some(cursor(&before)), 0, &|| true)
            .unwrap();
        assert!(after.revision > before.revision);
        assert_eq!(&*after.sources, &before.sources[1..]);
        service.retire("a");
        assert_eq!(service.snapshot(None, 0, &|| true).unwrap(), after);
    }

    #[test]
    fn capacity_rejects_overflow_and_retirement_releases_a_slot() {
        let service = Service::default();
        for i in 0..MAX_SOURCES {
            service
                .publish(Service::prepare(observation(&i.to_string(), 1)).unwrap())
                .unwrap();
        }
        let before = service.snapshot(None, 0, &|| true).unwrap();
        assert!(
            service
                .publish(Service::prepare(observation("new", 1)).unwrap())
                .is_err()
        );
        assert_eq!(service.snapshot(None, 0, &|| true).unwrap(), before);
        service.retire("0");
        service
            .publish(Service::prepare(observation("new", 1)).unwrap())
            .unwrap();
        let after = service.snapshot(None, 0, &|| true).unwrap();
        assert!(!after.sources.iter().any(|s| s.launch_id == "0"));
        assert!(after.sources.iter().any(|s| s.launch_id == "new" && s.live));
        assert!(after.sources.iter().any(|s| s.launch_id == "1" && s.live));
    }

    #[test]
    fn retirement_refunds_storage_bytes() {
        let service = Service::default();
        let large_observation = |id| {
            let mut source = observation(id, 1);
            source.report.accounts[0].observation = UsageObservation::Available {
                source_at_ms: None,
                windows: (0..5)
                    .map(|index| UsageWindow {
                        id: index.to_string(),
                        label: "Native quota".into(),
                        unit: UsageUnit::Requests {},
                        used: Some(1.0),
                        remaining: None,
                        limit: None,
                        resets_at_ms: None,
                        duration_seconds: None,
                        notes: vec!["x".repeat(256); MAX_WINDOW_NOTES],
                        limited: None,
                        next_expiry_at_ms: None,
                        observed_at_ms: Some(0),
                    })
                    .collect(),
            };
            source
        };
        service
            .publish(Service::prepare(large_observation("retiring")).unwrap())
            .unwrap();
        let next = large_observation("next");
        let rejected = service
            .publish(Service::prepare(next.clone()).unwrap())
            .unwrap_err();
        assert_eq!(
            rejected.to_string(),
            "session usage observation capacity exhausted"
        );
        service.retire("retiring");
        service
            .publish(Service::prepare(next.clone()).unwrap())
            .unwrap();
        let projection = service.snapshot(None, 0, &|| true).unwrap();
        assert_eq!(projection.sources.len(), 1);
        assert_eq!(*projection.sources[0], next);
    }

    #[test]
    fn pre_curation_snapshot_preserves_sparse_update_sample_times() {
        let service = Service::default();
        let mut source = observation("a", 1);
        let window = |id: &str, observed_at_ms| UsageWindow {
            id: id.into(),
            label: id.into(),
            unit: UsageUnit::Requests {},
            used: Some(1.0),
            remaining: None,
            limit: None,
            resets_at_ms: None,
            duration_seconds: None,
            notes: Vec::new(),
            limited: None,
            next_expiry_at_ms: None,
            observed_at_ms: Some(observed_at_ms),
        };
        let report = |windows| UsageObservation::Available {
            source_at_ms: None,
            windows,
        };
        source.report.accounts[0].observation =
            report(vec![window("old", 4), window("unknown", 0)]);
        service
            .publish(Service::prepare(source.clone()).unwrap())
            .unwrap();
        source.report.sequence = 2;
        source.report.accounts[0].observed_at_ms = 8;
        source.report.accounts[0].observation = report(vec![
            window("old", 4),
            window("unknown", 0),
            window("new", 8),
        ]);
        service
            .publish(Service::prepare(source.clone()).unwrap())
            .unwrap();
        let (revision, baseline) = service.baseline(None, 0, &|| true).unwrap();
        let legacy = legacy_reply(&service.instance_id, revision, &baseline.unwrap().sources);
        let decoded: UsageSnapshot = serde_json::from_value(legacy).unwrap();
        assert_eq!(decoded.sources, [source]);
    }

    fn cursor(snapshot: &UsageView) -> UsageCursor {
        UsageCursor {
            instance_id: snapshot.instance_id.clone(),
            revision: snapshot.revision,
        }
    }

    #[test]
    fn unchanged_usage_replies_are_idle_but_other_baselines_remain_complete() {
        let service = Service {
            waiters: Semaphore::new(1),
            ..Service::default()
        };
        service
            .publish(Service::prepare(observation("a", 1)).unwrap())
            .unwrap();
        let full = service.snapshot(None, 0, &|| true).unwrap();
        for wait_ms in [0, 1, 1] {
            let idle = service
                .snapshot(Some(cursor(&full)), wait_ms, &|| true)
                .unwrap();
            assert_eq!(cursor(&idle), cursor(&full));
            assert!(idle.sources.is_empty());
        }
        for after in [
            None,
            Some(UsageCursor {
                instance_id: "foreign".into(),
                revision: full.revision,
            }),
            Some(UsageCursor {
                revision: full.revision - 1,
                ..cursor(&full)
            }),
            Some(UsageCursor {
                revision: full.revision + 1,
                ..cursor(&full)
            }),
        ] {
            assert_eq!(
                service.snapshot(after, MAX_WAIT_MS, &|| true).unwrap(),
                full
            );
        }
    }

    #[test]
    fn usage_publication_and_retirement_advance_waits_without_losing_the_race() {
        for retire in [false, true] {
            let service = Service {
                waiters: Semaphore::new(1),
                ..Service::default()
            };
            service
                .publish(Service::prepare(observation("a", 1)).unwrap())
                .unwrap();
            let before = service.snapshot(None, 0, &|| true).unwrap();
            let checks = std::cell::Cell::new(0);
            let after = service
                .snapshot(Some(cursor(&before)), MAX_WAIT_MS, &|| {
                    checks.set(checks.get() + 1);
                    if checks.get() == 2 {
                        if retire {
                            service.retire("a");
                        } else {
                            service
                                .publish(Service::prepare(observation("a", 2)).unwrap())
                                .unwrap();
                        }
                    }
                    true
                })
                .unwrap();
            assert!(after.revision > before.revision);
            assert_eq!(after.instance_id, before.instance_id);
            if retire {
                assert!(after.sources.is_empty() && after.providers.is_empty());
            } else {
                assert_eq!(after.sources[0].report.sequence, 2);
                assert_eq!(after.sources[0].report.accounts[0].observed_at_ms, 10);
            }
            assert!(
                service
                    .snapshot(Some(cursor(&after)), 1, &|| true)
                    .unwrap()
                    .sources
                    .is_empty()
            );
        }
    }

    #[test]
    fn only_actual_usage_waits_consume_capacity_and_cancellation_releases_it() {
        let service = Service {
            waiters: Semaphore::new(1),
            ..Service::default()
        };
        service
            .publish(Service::prepare(observation("a", 1)).unwrap())
            .unwrap();
        let before = service.snapshot(None, 0, &|| true).unwrap();
        let checks = std::cell::Cell::new(0);
        let cancelled = service
            .snapshot(Some(cursor(&before)), MAX_WAIT_MS, &|| {
                checks.set(checks.get() + 1);
                if checks.get() == 1 {
                    return true;
                }
                let busy = service
                    .snapshot(Some(cursor(&before)), 1, &|| true)
                    .unwrap_err();
                assert_eq!(
                    busy.downcast_ref::<WaitBusy>().unwrap().0,
                    before.instance_id
                );
                assert_eq!(
                    service.snapshot(None, MAX_WAIT_MS, &|| true).unwrap(),
                    before
                );
                let foreign = UsageCursor {
                    instance_id: "foreign".into(),
                    revision: before.revision,
                };
                assert_eq!(
                    service
                        .snapshot(Some(foreign), MAX_WAIT_MS, &|| true)
                        .unwrap(),
                    before
                );
                assert!(
                    service
                        .snapshot(Some(cursor(&before)), 0, &|| true)
                        .unwrap()
                        .sources
                        .is_empty()
                );
                service
                    .publish(Service::prepare(observation("a", 2)).unwrap())
                    .unwrap();
                let changed = service
                    .snapshot(Some(cursor(&before)), MAX_WAIT_MS, &|| true)
                    .unwrap();
                assert_eq!(changed.sources[0].report.sequence, 2);
                false
            })
            .unwrap_err();
        assert_eq!(cancelled.to_string(), "usage observer disconnected");
        let current = service.snapshot(None, 0, &|| true).unwrap();
        assert!(
            service
                .snapshot(Some(cursor(&current)), 1, &|| true)
                .unwrap()
                .sources
                .is_empty()
        );
    }
}
