use super::*;
use bkpr_protocol::usage::*;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

const MAX_SOURCES: usize = 128;
const MAX_STORED_BYTES: usize = 512 * 1024;
const MAX_WAITERS: usize = 32;

/// Bounded, volatile session observations with revision-based subscriptions.
pub(crate) struct Service {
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
    source: UsageSource,
    bytes: usize,
}
struct State {
    instance_id: String,
    revision: u64,
    sources: BTreeMap<String, (UsageSource, usize)>,
    bytes: usize,
}
impl Default for Service {
    fn default() -> Self {
        Self {
            state: Mutex::new(State {
                instance_id: uuid::Uuid::new_v4().to_string(),
                revision: 1,
                sources: BTreeMap::new(),
                bytes: 0,
            }),
            changed: Condvar::new(),
            waiters: Semaphore::new(MAX_WAITERS),
        }
    }
}
impl Service {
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
            source,
            bytes: count.0,
        })
    }

    /// Publish under the caller's current launch authority barrier.
    pub(crate) fn publish(&self, prepared: Prepared) -> Result<()> {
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
        let old_bytes = old.map_or(0, |(_, bytes)| *bytes);
        let (retired_count, retired_bytes) = state
            .sources
            .values()
            .filter(|(s, _)| !s.live && s.launch_id != source.launch_id)
            .fold((0, 0), |(n, bytes), (_, size)| (n + 1, bytes + size));
        ensure!(
            state.bytes - old_bytes + source_bytes <= MAX_STORED_BYTES + retired_bytes
                && (old.is_some() || state.sources.len() - retired_count < MAX_SOURCES),
            "session usage observation capacity exhausted"
        );
        while state.bytes - old_bytes + source_bytes > MAX_STORED_BYTES
            || (!state.sources.contains_key(&source.launch_id)
                && state.sources.len() >= MAX_SOURCES)
        {
            let retired = state
                .sources
                .values()
                .filter(|(s, _)| !s.live && s.launch_id != source.launch_id)
                .min_by_key(|(s, _)| s.observed_at_ms)
                .map(|(s, _)| s.launch_id.clone());
            let Some(retired) = retired else {
                bail!("session usage observation capacity exhausted");
            };
            let (_, bytes) = state.sources.remove(&retired).unwrap();
            state.bytes -= bytes;
        }
        state.bytes = state.bytes - old_bytes + source_bytes;
        state
            .sources
            .insert(source.launch_id.clone(), (source, source_bytes));
        state.revision += 1;
        self.changed.notify_all();
        Ok(())
    }
    /// Mark only this launch's observations stale and wake subscribers.
    pub(crate) fn retire(&self, launch_id: &str) {
        let mut state = self.state.lock().unwrap();
        if let Some((source, _)) = state.sources.get_mut(launch_id)
            && source.live
        {
            source.live = false;
            state.revision += 1;
            self.changed.notify_all();
        }
    }
    fn snapshot(
        &self,
        after: Option<UsageCursor>,
        wait_ms: u32,
        connected: &dyn Fn() -> bool,
    ) -> Result<UsageSnapshot> {
        ensure!(wait_ms <= MAX_WAIT_MS, "usage wait exceeds limit");
        let deadline = Instant::now() + Duration::from_millis(u64::from(wait_ms));
        let unchanged = |state: &State| {
            after.as_ref().is_some_and(|cursor| {
                cursor.instance_id == state.instance_id && cursor.revision == state.revision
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
                        .map_err(|_| WaitBusy(state.instance_id.clone()))?,
                );
            }
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(100));
            state = self.changed.wait_timeout(state, wait).unwrap().0;
        }
        drop(admission);
        Ok(UsageSnapshot {
            instance_id: state.instance_id.clone(),
            revision: state.revision,
            sources: if unchanged(&state) {
                Vec::new()
            } else {
                state
                    .sources
                    .values()
                    .map(|(source, _)| source.clone())
                    .collect()
            },
        })
    }
}
impl Registry {
    /// Read or wait for a usage revision without holding registry locks.
    pub(crate) fn request_usage(
        &self,
        after: Option<UsageCursor>,
        wait_ms: u32,
        connected: &dyn Fn() -> bool,
    ) -> Result<Payload> {
        let service = Arc::clone(&self.inner.captures.lock().unwrap().usage);
        Ok(Payload::Control(serde_json::to_value(
            service.snapshot(after, wait_ms, connected)?,
        )?))
    }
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
        let after = service.snapshot(None, 0, &|| true).unwrap();
        assert!(after.revision > before.revision);
        assert!(
            !after
                .sources
                .iter()
                .find(|s| s.launch_id == "a")
                .unwrap()
                .live
        );
        assert!(
            after
                .sources
                .iter()
                .find(|s| s.launch_id == "b")
                .unwrap()
                .live
        );
        assert_eq!(after.sources[0].report.accounts[0].observed_at_ms, 10);
    }

    #[test]
    fn capacity_rejects_live_overflow_but_reclaims_retired_sources() {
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

    fn cursor(snapshot: &UsageSnapshot) -> UsageCursor {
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
            assert_eq!(after.sources[0].live, !retire);
            assert_eq!(after.sources[0].report.sequence, if retire { 1 } else { 2 });
            assert_eq!(after.sources[0].report.accounts[0].observed_at_ms, 10);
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
