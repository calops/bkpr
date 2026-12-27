use super::{Catalog, Page, PaneBrowser, rows};
use crate::{EndpointRequest, FiniteWork, PaneCatalog, SessionEntry};
use bkpr_foreground_transport::NotificationDestination;
use bkpr_mobile_core::push::{
    DISTRIBUTOR_ICON, Job, Next, Notifications, PAIRING_POLL, TAP_OPENING, TAP_UNAVAILABLE,
    TAP_WHILE_EDITING, TAP_WORKSPACE_UNAVAILABLE, Target,
};
use bkpr_mobile_preview::{PushDestination, PushDistributor as DistributorRow, PushHost};
use slint::{Model, SharedString, Timer, TimerMode};
use std::{rc::Rc, sync::Arc};

pub use bkpr_mobile_core::push::{PushChallenge, PushDistributor, PushPlatform, PushTap};

/// Runs the shared pairing state's jobs and projects it into Slint.
#[derive(Default)]
pub(super) struct PushControls {
    state: Notifications,
    worker: Option<FiniteWork>,
    pairing_timer: Timer,
    shown_distributors: Option<Arc<[PushDistributor]>>,
}

impl PaneBrowser {
    /// Attach the Android connector without registering an endpoint or requesting permission.
    pub fn configure_push(self: &Rc<Self>, platform: impl PushPlatform + 'static) {
        self.push.borrow_mut().state.configure(Arc::new(platform));
        self.view.set_push_supported(true);
        self.push_platform_changed();
    }

    pub(super) fn bind_push_controls(owner: &Rc<Self>) {
        let weak = Rc::downgrade(owner);
        owner.view.on_open_settings(move || {
            if let Some(owner) = weak
                .upgrade()
                .filter(|owner| owner.page.get() == Page::Home && owner.view.get_can_connect())
            {
                owner.cancel_pending_tap();
                owner.show(Page::Settings);
                owner.push_platform_changed();
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_push_platform_changed(move || {
            if let Some(owner) = weak.upgrade() {
                owner.push_platform_changed();
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_push_permission(move || {
            if let Some(owner) = weak.upgrade() {
                owner.settings_push(Notifications::request_permission);
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_push_list(move |id| {
            if let Some(owner) = weak.upgrade() {
                owner.settings_push(|push| push.list(&id));
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_push_pair(move |id, distributor, cidrs| {
            if let Some(owner) = weak.upgrade() {
                owner.settings_push(|push| push.pair(&id, &distributor, &cidrs));
            }
        });
        let weak = Rc::downgrade(owner);
        owner
            .view
            .on_push_revoke(move |id, destination, generation| {
                if let Some(owner) = weak.upgrade()
                    && let Ok(generation) = generation.parse::<u64>()
                {
                    owner.settings_push(|push| push.revoke(&id, &destination, generation));
                }
            });
    }

    fn push_available(&self) -> bool {
        self.view.get_can_connect() && self.terminal_foreground.get()
    }

    /// Bring the pairing state up to date with the app before asking it for work.
    fn with_push<T>(&self, action: impl FnOnce(&mut Notifications) -> T) -> T {
        let targets = self.connections.borrow().notification_targets();
        let mut push = self.push.borrow_mut();
        push.state.set_available(self.push_available());
        push.state.set_targets(targets);
        action(&mut push.state)
    }

    pub(super) fn push_platform_changed(self: &Rc<Self>) {
        if !self.push.borrow().state.supported() {
            return;
        }
        let job = self.with_push(|push| {
            push.changed();
            push.advance()
        });
        self.run_push(job);
    }

    /// Start work requested from the visible Settings page.
    fn settings_push(self: &Rc<Self>, request: impl FnOnce(&mut Notifications) -> Option<Job>) {
        if self.page.get() == Page::Settings {
            let job = self.with_push(request);
            self.run_push(job);
        }
    }

    fn run_push(self: &Rc<Self>, job: Option<Job>) {
        if let Some(job) = job {
            let weak = Rc::downgrade(self);
            let mut push = self.push.borrow_mut();
            let started = FiniteWork::start(
                &mut push.worker,
                move || async move { Ok(job.run().await) },
                move |result| {
                    let Some(owner) = weak.upgrade() else { return };
                    let next = owner.with_push(|push| match result {
                        Ok(completion) => push.complete(completion),
                        Err(_) => {
                            push.abandon();
                            Next::default()
                        }
                    });
                    owner.follow_push(next);
                },
            );
            if started.is_err() {
                push.state.abandon();
            }
        }
        self.publish_push();
        self.schedule_pairing();
    }

    fn follow_push(self: &Rc<Self>, next: Next) {
        if let Some(visit) = next.visit
            && self.page.get() == Page::Home
            && self.push_available()
        {
            match visit {
                Ok(visit) => self.open_notified_session(
                    &visit.host,
                    visit.endpoint,
                    visit.sessions,
                    visit.panes,
                    visit.destination,
                ),
                Err(notice) => self.view.set_notification_notice(notice.into()),
            }
        }
        match next.tap {
            Some(tap) => self.navigate_push(tap),
            None => self.run_push(next.job),
        }
    }

    fn schedule_pairing(self: &Rc<Self>) {
        let push = self.push.borrow();
        push.pairing_timer.stop();
        if self.page.get() != Page::Settings {
            return;
        }
        let Some(host) = push.state.pairing_host().map(str::to_owned) else {
            return;
        };
        let weak = Rc::downgrade(self);
        push.pairing_timer
            .start(TimerMode::SingleShot, PAIRING_POLL, move || {
                if let Some(owner) = weak.upgrade() {
                    owner.settings_push(|push| push.poll_pairing(&host));
                }
            });
    }

    fn publish_push(&self) {
        let view = self.with_push(|push| push.view());
        if !view.supported {
            return;
        }
        self.view.set_push_busy(view.busy);
        self.view.set_push_hosts_ready(view.hosts_ready);
        self.view.set_push_permission_needed(view.permission_needed);
        self.view.set_push_status(view.status.into());
        self.publish_distributors();
        let projected: Vec<_> = view
            .hosts
            .into_iter()
            .map(|host| PushHost {
                id: host.id.into(),
                label: host.label.into(),
                status: host.status.into(),
                show_devices: host.show_devices,
                pairing: host.pairing,
                pair_label: host.pair_label.into(),
                can_pair: host.can_pair,
                destinations: rows(host.destinations.into_iter().map(|row| PushDestination {
                    id: row.id.into(),
                    generation: row.generation.to_string().into(),
                    label: row.label.into(),
                    state: row.state.into(),
                    revocable: row.revocable,
                })),
            })
            .collect();
        let current = self.view.get_push_hosts();
        if current.row_count() == projected.len()
            && current
                .iter()
                .zip(&projected)
                .all(|(old, new)| old.id == new.id)
        {
            for (index, row) in projected.into_iter().enumerate() {
                current.set_row_data(index, row);
            }
        } else {
            self.view.set_push_hosts(rows(projected.into_iter()));
        }
    }

    fn publish_distributors(&self) {
        let mut push = self.push.borrow_mut();
        let distributors = push.state.distributors().clone();
        if push
            .shown_distributors
            .as_ref()
            .is_some_and(|shown| Arc::ptr_eq(shown, &distributors))
        {
            return;
        }
        self.view
            .set_push_distributors(rows(distributors.iter().map(|distributor| {
                DistributorRow {
                    id: distributor.id.as_str().into(),
                    label: distributor.label.as_str().into(),
                    icon: distributor
                        .icon
                        .as_deref()
                        .map_or_else(slint::Image::default, |icon| {
                            slint::Image::from_rgba8_premultiplied(
                                slint::SharedPixelBuffer::clone_from_slice(
                                    icon,
                                    DISTRIBUTOR_ICON,
                                    DISTRIBUTOR_ICON,
                                ),
                            )
                        }),
                }
            })));
        push.shown_distributors = Some(distributors);
    }

    pub(super) fn pause_push(&self) {
        let tapped = {
            let mut push = self.push.borrow_mut();
            push.pairing_timer.stop();
            FiniteWork::cancel(&mut push.worker);
            push.state.pause()
        };
        if tapped {
            self.view.set_notification_notice(TAP_UNAVAILABLE.into());
        }
        self.publish_push();
    }

    pub(super) fn cancel_pending_tap(&self) {
        let opening = self.push.borrow().state.opening_tap();
        if opening {
            self.pause_push();
            self.view.set_notification_notice("".into());
        }
    }

    pub(super) fn invalidate_push_host(&self, host: &str) {
        self.with_push(|push| push.invalidate_host(host));
        FiniteWork::cancel(&mut self.push.borrow_mut().worker);
    }

    pub(super) fn publish_push_profiles(self: &Rc<Self>) {
        self.with_push(Notifications::profiles_changed);
        self.push_platform_changed();
    }

    pub(super) fn invalidate_push_identity(&self, targets: Vec<Target>) {
        let mut push = self.push.borrow_mut();
        push.state.invalidate_identity(targets);
        FiniteWork::cancel(&mut push.worker);
    }

    fn navigate_push(self: &Rc<Self>, tap: PushTap) {
        if self.view.get_profile_open() {
            self.view.set_notification_notice(TAP_WHILE_EDITING.into());
            self.push_platform_changed();
            return;
        }
        self.leave_for_notification();
        let job = self.with_push(|push| push.open_tap(tap));
        self.view.set_notification_notice(
            if job.is_some() {
                TAP_OPENING
            } else {
                TAP_UNAVAILABLE
            }
            .into(),
        );
        self.run_push(job);
    }

    fn leave_for_notification(&self) {
        if self.page.get() == Page::Home {
            return;
        }
        self.view.invoke_back_interrupted();
        let notice = self.retirement_notice();
        if self.page.get() == Page::Workspaces {
            self.save_workspace_scroll();
        }
        self.runtime.borrow_mut().pause();
        self.clear_reader();
        self.refreshing.take();
        self.back_to_home(false);
        if !notice.is_empty() {
            self.view.set_message(notice.into());
        }
    }

    fn open_notified_session(
        self: &Rc<Self>,
        host: &str,
        endpoint: Arc<EndpointRequest>,
        sessions: Vec<SessionEntry>,
        panes: PaneCatalog,
        destination: NotificationDestination,
    ) {
        let mut connections = self.connections.borrow_mut();
        let picks = connections.notification_visit_picks(host);
        let mut remotes = self.remotes.borrow_mut();
        let catalog = if let Some(index) = remotes.index(host) {
            let catalog = &mut remotes.connected[index];
            catalog.apply_sessions(sessions, picks.unwrap_or(&[]));
            catalog
        } else {
            let mut catalog = Catalog::new(host.into(), endpoint, sessions, picks.unwrap_or(&[]));
            catalog.notification_only = picks.is_none();
            remotes.connected.push(catalog);
            remotes
                .connected
                .last_mut()
                .expect("notification visit admitted")
        };
        if let Some(index) = catalog.visit_index(&panes.session.session_id) {
            let visit = catalog
                .visits
                .remove(index)
                .expect("located workspace visit");
            self.publish_overview(&visit);
            self.view.set_workspace_scroll(visit.scroll);
            catalog.select_panes(Some(visit.panes.clone()));
            catalog.visits.push_front(visit);
        } else {
            self.clear_overview();
        }
        self.view.set_catalog_sessions(catalog.row.sessions.clone());
        remotes.selected = Some(host.into());
        drop(remotes);
        drop(connections);
        self.view.set_usage_open(-1);
        self.publish_remotes();
        self.view.set_notification_notice("".into());
        self.show(Page::FindingPanes);
        let workspace = destination.workspace_id().map(str::to_owned);
        let workspace_exists = workspace.as_deref().is_none_or(|id| {
            panes
                .workspaces
                .iter()
                .any(|workspace| workspace.workspace_id == id)
        });
        self.apply_workspaces(
            panes,
            workspace
                .as_deref()
                .map_or_else(SharedString::default, Into::into),
            false,
        );
        match destination {
            NotificationDestination::Workspace { .. } => {}
            NotificationDestination::Chat {
                workspace_id,
                channel_id,
                message_id,
                sequence,
            } => {
                if !workspace_exists || !self.select_workspace(&workspace_id) {
                    self.view
                        .set_notification_notice(TAP_WORKSPACE_UNAVAILABLE.into());
                    self.view
                        .set_catalog_status(TAP_WORKSPACE_UNAVAILABLE.into());
                    return;
                }
                self.open_workspace_chat_target(Some(super::chat::ChatTarget {
                    channel_id: channel_id.0,
                    message_id: message_id.0,
                    sequence,
                }));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use bkpr_foreground_transport::{PushRevision, PushSubscription};

    fn workspace_tap() -> PushTap {
        PushTap {
            instance: "instance".into(),
            store_id: "store".into(),
            session_id: "session".into(),
            notification_id: "notification".into(),
            destination: Some("workspace".into()),
            workspace_id: Some("workspace".into()),
            channel_id: None,
            message_id: None,
            sequence: None,
        }
    }

    #[test]
    fn unverified_tap_instance_shows_the_honest_unavailable_notice() {
        use super::super::reconnect::tests::browser;
        let owner = browser();
        owner.view.set_manual_connection(true);
        owner.view.set_can_connect(true);
        owner.navigate_push(workspace_tap());
        assert_eq!(
            owner.view.get_notification_notice().as_str(),
            TAP_UNAVAILABLE
        );
    }

    struct IdlePush;

    impl PushPlatform for IdlePush {
        fn distributors(&self) -> Result<Vec<PushDistributor>> {
            unreachable!()
        }
        fn notifications_allowed(&self) -> Result<bool> {
            unreachable!()
        }
        fn request_permission(&self) -> Result<()> {
            unreachable!()
        }
        fn register(&self, _: &str, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
        fn unregister(&self, _: &str) -> Result<()> {
            unreachable!()
        }
        fn pending_revoke(&self, _: &str) -> Result<Option<PushRevision>> {
            unreachable!()
        }
        fn prepare_revoke(&self, _: &str, _: &PushRevision) -> Result<()> {
            unreachable!()
        }
        fn resolve_revoke(&self, _: &str, _: &PushRevision, _: bool) -> Result<()> {
            unreachable!()
        }
        fn registration_status(&self, _: &str) -> Result<Option<String>> {
            unreachable!()
        }
        fn endpoint(&self, _: &str) -> Result<Option<PushSubscription>> {
            unreachable!()
        }
        fn challenge(&self, _: &str, _: &str, _: u64) -> Result<Option<PushChallenge>> {
            unreachable!()
        }
        fn confirmed_destination(&self, _: &str) -> Result<Option<PushRevision>> {
            unreachable!()
        }
        fn mark_confirmed(&self, _: &str, _: &PushRevision, _: &str) -> Result<()> {
            unreachable!()
        }
        fn take_tap(&self) -> Result<Option<PushTap>> {
            unreachable!()
        }
    }

    #[test]
    fn tap_that_cannot_start_does_not_claim_to_be_opening() {
        use super::super::reconnect::tests::{browser, notified_host};
        let owner = browser();
        let instance = notified_host(&owner);
        owner.configure_push(IdlePush);
        assert!(!owner.push_available());
        let known = owner.connections.borrow().notification_targets();
        assert_eq!(known.map(|targets| targets.len()), Some(1));
        owner.navigate_push(PushTap {
            instance,
            ..workspace_tap()
        });
        assert_eq!(
            owner.view.get_notification_notice().as_str(),
            TAP_UNAVAILABLE
        );
    }

    #[test]
    fn tap_navigation_opens_workspace_or_chat_and_reports_missing_workspace() {
        use super::super::reconnect::tests::{browser, workspace_visit};
        let owner = browser();
        let (host, endpoint, panes) = workspace_visit(&owner);
        let sessions = vec![SessionEntry {
            name: panes.session.name.clone(),
            session_id: panes.session.session_id.clone(),
            running: true,
            daemon_id: Some(panes.session.daemon_id.clone()),
        }];
        // Cold start: no connected visit remains, but the verified catalog opens directly.
        owner.suspend();
        assert!(owner.page.get() == Page::Home);
        owner.open_notified_session(
            &host,
            endpoint.clone(),
            sessions.clone(),
            (*panes).clone(),
            NotificationDestination::Workspace {
                workspace_id: Some("workspace".into()),
            },
        );
        assert!(owner.page.get() == Page::Workspaces);
        assert_eq!(owner.view.get_locate_workspace().as_str(), "workspace");

        // Warm visit: chat destination selects the workspace and enters the target channel.
        let destination = NotificationDestination::Chat {
            workspace_id: "workspace".into(),
            channel_id: bkpr_protocol::channels::ChannelId("channel-target".into()),
            message_id: bkpr_protocol::channels::MessageId("message-target".into()),
            sequence: 12,
        };
        owner.open_notified_session(
            &host,
            endpoint.clone(),
            sessions.clone(),
            (*panes).clone(),
            destination,
        );
        {
            let remotes = owner.remotes.borrow();
            let catalog = remotes.selected().unwrap();
            assert_eq!(catalog.workspace, Some(0));
            let target = catalog
                .chat
                .target
                .as_ref()
                .expect("chat destination target");
            assert_eq!(target.channel_id, "channel-target");
            assert_eq!(target.message_id, "message-target");
            assert_eq!(target.sequence, 12);
        }
        assert!(matches!(
            owner.page.get(),
            Page::LoadingChannels | Page::History
        ));
        owner.suspend();
    }

    #[test]
    fn tap_navigation_reports_unavailable_workspace_honestly() {
        use super::super::reconnect::tests::{browser, workspace_visit};
        let owner = browser();
        let (host, endpoint, panes) = workspace_visit(&owner);
        let sessions = vec![SessionEntry {
            name: panes.session.name.clone(),
            session_id: panes.session.session_id.clone(),
            running: true,
            daemon_id: Some(panes.session.daemon_id.clone()),
        }];
        owner.open_notified_session(
            &host,
            endpoint.clone(),
            sessions.clone(),
            (*panes).clone(),
            NotificationDestination::Workspace {
                workspace_id: Some("missing-workspace".into()),
            },
        );
        assert!(
            owner
                .view
                .get_catalog_status()
                .as_str()
                .contains("no longer available")
        );
        owner.open_notified_session(
            &host,
            endpoint,
            sessions,
            (*panes).clone(),
            NotificationDestination::Chat {
                workspace_id: "missing-workspace".into(),
                channel_id: bkpr_protocol::channels::ChannelId("channel".into()),
                message_id: bkpr_protocol::channels::MessageId("message".into()),
                sequence: 1,
            },
        );
        assert_eq!(
            owner.view.get_notification_notice().as_str(),
            TAP_WORKSPACE_UNAVAILABLE
        );
    }
}
