use super::{Page, PaneBrowser};
use crate::{EndpointRequest, FiniteWork};
use anyhow::Result;
use bkpr_foreground_transport::{AuthorityChanged, SessionInfo, watch_usage};
use bkpr_mobile_preview::usage_projection;
use slint::{Model, Timer, TimerMode};
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{mpsc, watch};

#[derive(Clone)]
struct Target {
    host: String,
    endpoint: Arc<EndpointRequest>,
    session: SessionInfo,
}

impl Target {
    fn same(&self, other: &Self) -> bool {
        self.host == other.host
            && Arc::ptr_eq(&self.endpoint, &other.endpoint)
            && self.session == other.session
    }
}

pub(super) struct Usage {
    owner: Weak<PaneBrowser>,
    target: Option<Target>,
    worker: Option<FiniteWork>,
    projection: Option<slint::JoinHandle<()>>,
    valid: Rc<Cell<bool>>,
    eligible: bool,
    attempted: bool,
    current: bool,
    error: Option<String>,
    timer: Timer,
    scheduled_at_ms: Option<u64>,
}

impl Default for Usage {
    fn default() -> Self {
        Self {
            owner: Weak::new(),
            target: None,
            worker: None,
            projection: None,
            valid: Rc::new(Cell::new(false)),
            eligible: true,
            attempted: false,
            current: false,
            error: None,
            timer: Timer::default(),
            scheduled_at_ms: None,
        }
    }
}

impl Usage {
    fn stop_clock(&mut self) {
        self.timer.stop();
        self.scheduled_at_ms = None;
    }

    fn stop(&mut self) {
        self.valid.set(false);
        if let Some(projection) = self.projection.take() {
            projection.abort();
        }
        FiniteWork::cancel(&mut self.worker);
        self.attempted = false;
        self.current = false;
        self.stop_clock();
    }

    pub(super) fn shutdown(mut self) -> Result<()> {
        self.stop();
        if let Some(work) = self.worker.take() {
            work.worker.join()?;
        }
        Ok(())
    }
}

impl Drop for Usage {
    fn drop(&mut self) {
        self.stop();
    }
}

impl PaneBrowser {
    pub(super) fn bind_usage(owner: &Rc<Self>) {
        owner.usage.borrow_mut().owner = Rc::downgrade(owner);
        let weak = Rc::downgrade(owner);
        owner.view.on_usage_visibility_changed(move |visible| {
            if let Some(owner) = weak.upgrade() {
                if visible {
                    let weak = Rc::downgrade(&owner);
                    let mut usage = owner.usage.borrow_mut();
                    usage.scheduled_at_ms = None;
                    usage
                        .timer
                        .start(TimerMode::SingleShot, Duration::ZERO, move || {
                            if let Some(owner) = weak.upgrade() {
                                owner.refresh_usage_time();
                            }
                        });
                } else {
                    owner.usage.borrow_mut().stop_clock();
                }
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_toggle_usage(move |expanded| {
            let Some(owner) = weak.upgrade() else { return };
            if let Some(visit) = owner
                .remotes
                .borrow_mut()
                .selected_mut()
                .and_then(|catalog| catalog.visits.front_mut())
            {
                visit.usage_expanded = expanded;
            }
            owner.refresh_usage_time();
        });
    }

    pub(super) fn pause_usage(&self) {
        let mut usage = self.usage.borrow_mut();
        usage.eligible = false;
        usage.stop();
        drop(usage);
        self.project_usage();
    }

    pub(super) fn resume_usage(&self) {
        self.usage.borrow_mut().eligible = true;
        self.reconcile_usage();
    }

    pub(super) fn reconcile_usage(&self) {
        let target = if self.page.get() == Page::Workspaces
            && self.terminal_foreground.get()
            && !self.backgrounded.get()
            && self.view.get_can_connect()
            && self.usage.borrow().eligible
        {
            self.remotes.borrow().selected().and_then(|catalog| {
                catalog.panes.as_ref().map(|panes| Target {
                    host: catalog.row.id.to_string(),
                    endpoint: catalog.endpoint.clone(),
                    session: panes.session.clone(),
                })
            })
        } else {
            None
        };
        let Some(target) = target else {
            self.usage.borrow_mut().stop();
            self.project_usage();
            return;
        };
        let mut usage = self.usage.borrow_mut();
        if usage.attempted && usage.target.as_ref().is_some_and(|old| old.same(&target)) {
            return;
        }
        usage.stop();
        usage.target = Some(target.clone());
        usage.attempted = true;
        usage.error = None;
        usage.valid = Rc::new(Cell::new(true));
        let valid = usage.valid.clone();
        let weak = usage.owner.clone();
        let (updates, mut inbox) = mpsc::channel(1);
        let source = target.clone();
        let projection = slint::spawn_local(async move {
            while let Some(snapshot) = inbox.recv().await {
                let Some(owner) = weak.upgrade().filter(|_| valid.get()) else {
                    return;
                };
                owner.receive_usage(&source, &snapshot);
            }
        });
        let started: Result<()> = (|| {
            usage.projection = Some(projection?);
            let endpoint = target.endpoint.clone();
            let valid = usage.valid.clone();
            let weak = usage.owner.clone();
            FiniteWork::start(
                &mut usage.worker,
                move || async move {
                    let (_stop, stopped) = watch::channel(false);
                    watch_usage(
                        &endpoint.config,
                        &endpoint.pin,
                        &endpoint.identity,
                        &target.session,
                        stopped,
                        updates,
                    )
                    .await
                },
                move |result| {
                    let Some(owner) = weak.upgrade().filter(|_| valid.get()) else {
                        return;
                    };
                    let mut usage = owner.usage.borrow_mut();
                    valid.set(false);
                    if let Some(projection) = usage.projection.take() {
                        projection.abort();
                    }
                    usage.current = false;
                    usage.error = Some(match result {
                        Ok(()) => "Usage subscription ended".into(),
                        Err(error) => {
                            if error.is::<AuthorityChanged>()
                                && let Some(visit) = owner
                                    .remotes
                                    .borrow_mut()
                                    .selected_mut()
                                    .and_then(|catalog| catalog.visits.front_mut())
                            {
                                visit.usage = None;
                            }
                            format!("Usage unavailable: {error:#}")
                        }
                    });
                    drop(usage);
                    owner.project_usage();
                },
            )
        })();
        if let Err(error) = started {
            usage.stop();
            usage.attempted = true;
            usage.error = Some(format!("Usage unavailable: {error}"));
        }
        drop(usage);
        self.project_usage();
    }

    fn receive_usage(&self, source: &Target, snapshot: &bkpr_foreground_transport::UsageView) {
        if !self.usage.borrow().valid.get() || !self.accepts_usage(source) {
            return;
        }
        let projection = usage_projection(snapshot, display_now_ms(), &self.usage_thresholds);
        if let Some(visit) = self
            .remotes
            .borrow_mut()
            .selected_mut()
            .and_then(|catalog| catalog.visits.front_mut())
        {
            visit.usage = Some(Rc::new(RefCell::new(projection)));
        }
        self.usage.borrow_mut().current = true;
        self.project_usage();
    }

    fn accepts_usage(&self, target: &Target) -> bool {
        self.page.get() == Page::Workspaces
            && self.terminal_foreground.get()
            && !self.backgrounded.get()
            && self.view.get_can_connect()
            && self
                .usage
                .borrow()
                .target
                .as_ref()
                .is_some_and(|current| current.same(target))
            && self.remotes.borrow().selected().is_some_and(|catalog| {
                catalog.row.id == target.host
                    && Arc::ptr_eq(&catalog.endpoint, &target.endpoint)
                    && catalog
                        .panes
                        .as_ref()
                        .is_some_and(|panes| panes.session == target.session)
            })
    }

    fn project_usage(&self) {
        let cached = self
            .remotes
            .borrow()
            .selected()
            .and_then(|catalog| catalog.visits.front().and_then(|visit| visit.usage.clone()));
        let usage = self.usage.borrow();
        let notice = match (&cached, &usage.error) {
            (Some(_), Some(error)) => format!("Cached observations · {error}"),
            (None, Some(error)) => error.clone(),
            (Some(projection), None) if usage.current => {
                if projection.borrow().accounts().row_count() == 0 {
                    "No usage reported by native harnesses".into()
                } else {
                    "Quantity observation ages are shown below".into()
                }
            }
            (Some(_), None) => if usage.attempted {
                "Cached observations · refreshing"
            } else {
                "Cached observations · updates paused"
            }
            .into(),
            (None, None) => if usage.attempted {
                "Reading usage observations…"
            } else {
                "Usage unknown · updates paused"
            }
            .into(),
        };
        let is_cached = !usage.current;
        drop(usage);
        let accounts = cached
            .as_ref()
            .map(|projection| projection.borrow().accounts())
            .unwrap_or_default();
        self.view.set_usage_accounts(accounts);
        self.view.set_usage_details(
            cached
                .as_ref()
                .map(|projection| projection.borrow().details())
                .unwrap_or_default(),
        );
        self.view.set_usage_requirements(
            cached
                .as_ref()
                .map(|projection| projection.borrow().requirements())
                .unwrap_or_default(),
        );
        self.view.set_usage_cached(is_cached);
        self.view.set_usage_notice(notice.into());
        self.refresh_usage_time();
    }

    fn refresh_usage_time(&self) {
        let visible = self.view.get_usage_visible()
            && self.page.get() == Page::Workspaces
            && self.terminal_foreground.get()
            && !self.backgrounded.get()
            && self.view.get_can_connect();
        let eligible = self.usage.borrow().eligible;
        if !visible || !eligible {
            self.usage.borrow_mut().stop_clock();
            return;
        }
        let projection = self
            .remotes
            .borrow()
            .selected()
            .and_then(|catalog| catalog.visits.front().and_then(|visit| visit.usage.clone()));
        let now_ms = display_now_ms();
        let next = projection.and_then(|projection| {
            projection
                .borrow_mut()
                .refresh_time(now_ms, self.view.get_usage_details_shown())
        });
        if !self.view.get_usage_visible() {
            self.usage.borrow_mut().stop_clock();
            return;
        }
        let mut usage = self.usage.borrow_mut();
        if usage.scheduled_at_ms == next && usage.timer.running() {
            return;
        }
        usage.timer.stop();
        usage.scheduled_at_ms = next;
        if let Some(deadline) = next {
            let weak = usage.owner.clone();
            usage.timer.start(
                TimerMode::SingleShot,
                Duration::from_millis(deadline.saturating_sub(now_ms).max(1)),
                move || {
                    if let Some(owner) = weak.upgrade() {
                        owner.refresh_usage_time();
                    }
                },
            );
        }
    }
}

fn display_now_ms() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::reconnect::tests::{browser, workspace_visit};
    use bkpr_protocol::{
        HarnessKind,
        usage::{
            AccountUsage, UsageAccount, UsageDetail, UsageGroupKind, UsageObservation,
            UsageProvider, UsageReport, UsageReportRef, UsageSource, UsageSummary,
            UsageVersionRequirement, UsageView,
        },
    };

    fn snapshot(reason: &str) -> UsageView {
        let reference = UsageReportRef(0, 0);
        UsageView {
            instance_id: "usage-incarnation".into(),
            revision: 1,
            sources: [Arc::new(UsageSource {
                launch_id: "launch".into(),
                pane_id: "pane".into(),
                harness: HarnessKind::Codex,
                observed_at_ms: 60_000,
                live: true,
                report: UsageReport {
                    sequence: 1,
                    active: Vec::new(),
                    version_requirement: None,
                    accounts: vec![AccountUsage {
                        account: UsageAccount {
                            provider_id: "provider".into(),
                            provider_name: "Provider".into(),
                            account_id: None,
                            account_label: None,
                            local_id: None,
                        },
                        observed_at_ms: 0,
                        observation: UsageObservation::Unavailable {
                            reason: reason.into(),
                        },
                    }],
                },
            })]
            .into(),
            accounts: vec![reference],
            focus: vec![vec![0]],
            providers: vec![UsageProvider {
                multiple_accounts: false,
                summary: vec![UsageSummary {
                    kind: UsageGroupKind::Unverified,
                    accounts: vec![0],
                    reports: vec![reference],
                    selected: reference,
                    windows: Vec::new(),
                    agents: 1,
                }],
                details: vec![UsageDetail {
                    accounts: vec![0],
                    reports: vec![reference],
                    agents: 1,
                    oldest_at_ms: 0,
                }],
            }],
        }
    }

    fn admit(owner: &PaneBrowser) -> Target {
        let (host, endpoint, panes) = workspace_visit(owner);
        owner.terminal_foreground.set(true);
        let target = Target {
            host: host.to_string(),
            endpoint,
            session: panes.session.clone(),
        };
        let mut usage = owner.usage.borrow_mut();
        usage.target = Some(target.clone());
        usage.valid.set(true);
        usage.attempted = true;
        target
    }

    #[test]
    fn pause_keeps_cached_content_but_rejects_late_source_updates() {
        let owner = browser();
        let target = admit(&owner);
        owner.receive_usage(&target, &snapshot("not yet reported"));
        assert!(
            owner
                .view
                .get_usage_accounts()
                .row_data(0)
                .unwrap()
                .status
                .contains("not yet reported")
        );
        owner.pause_usage();
        owner.receive_usage(&target, &snapshot("late replacement"));
        assert!(
            owner
                .view
                .get_usage_accounts()
                .row_data(0)
                .unwrap()
                .status
                .contains("not yet reported")
        );
        assert!(
            owner
                .view
                .get_usage_notice()
                .starts_with("Cached observations")
        );
        assert!(!owner.view.get_usage_notice().contains("refreshing"));
    }

    #[test]
    fn session_replacement_does_not_inherit_usage_or_disclosure() {
        let owner = browser();
        let target = admit(&owner);
        owner.view.set_manual_connection(true);
        owner.receive_usage(&target, &snapshot("old runtime"));
        owner.view.set_usage_expanded(true);
        owner.view.invoke_toggle_usage(true);
        owner.terminal_foreground.set(false);
        let mut replacement = owner
            .remotes
            .borrow()
            .selected()
            .unwrap()
            .panes
            .as_ref()
            .unwrap()
            .as_ref()
            .clone();
        replacement.session.session_instance_id = "replacement".into();
        owner.apply_workspaces(replacement, "".into(), false);
        owner.receive_usage(&target, &snapshot("late old runtime"));
        assert_eq!(owner.view.get_usage_accounts().row_count(), 0);
        assert!(!owner.view.get_usage_expanded());
        assert!(owner.view.get_usage_notice().contains("unknown"));
    }

    #[test]
    fn snapshot_withdrawal_clears_previous_accounts_without_fabricating_zero() {
        let owner = browser();
        let target = admit(&owner);
        owner.receive_usage(&target, &snapshot("not reported"));
        let empty = UsageView {
            instance_id: "usage-incarnation".into(),
            revision: 2,
            ..UsageView::default()
        };
        owner.receive_usage(&target, &empty);
        assert_eq!(owner.view.get_usage_accounts().row_count(), 0);
        assert_eq!(
            owner.view.get_usage_notice(),
            "No usage reported by native harnesses"
        );
    }

    #[test]
    fn accountless_version_warning_withdrawal_and_pause_remain_visit_scoped() {
        let owner = browser();
        let target = admit(&owner);
        let mut unsupported = snapshot("unused");
        let source = Arc::make_mut(&mut Arc::make_mut(&mut unsupported.sources)[0]);
        source.report.accounts.clear();
        source.report.version_requirement = Some(UsageVersionRequirement {
            actual_version: None,
            minimum_version: "2.0.0".into(),
        });
        unsupported.accounts.clear();
        unsupported.providers.clear();
        unsupported.focus[0].clear();
        owner.receive_usage(&target, &unsupported);
        assert_eq!(owner.view.get_usage_accounts().row_count(), 0);
        assert_eq!(owner.view.get_usage_details().row_count(), 0);
        assert!(
            owner
                .view
                .get_usage_requirements()
                .row_data(0)
                .unwrap()
                .message
                .contains("2.0.0")
        );
        let withdrawn = UsageView {
            instance_id: unsupported.instance_id.clone(),
            revision: unsupported.revision + 1,
            ..UsageView::default()
        };
        owner.receive_usage(&target, &withdrawn);
        assert_eq!(owner.view.get_usage_requirements().row_count(), 0);
        unsupported.revision += 2;
        owner.receive_usage(&target, &unsupported);
        owner.pause_usage();
        assert!(owner.view.get_usage_cached());
        unsupported.revision += 1;
        Arc::make_mut(&mut Arc::make_mut(&mut unsupported.sources)[0])
            .report
            .version_requirement
            .as_mut()
            .unwrap()
            .minimum_version = "3.0.0".into();
        owner.receive_usage(&target, &unsupported);
        assert!(
            owner
                .view
                .get_usage_requirements()
                .row_data(0)
                .unwrap()
                .message
                .contains("2.0.0")
        );
    }
}
