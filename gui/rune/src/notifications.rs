//! Push pairing in Settings and direct navigation from explicit alert activations.

use crate::model::{Command, Load, Model, Occurrence, Page, Visit};
use bkpr_foreground_transport::{HostProfile, NotificationDestination};
use bkpr_mobile_core::chat_images::Cancellation;
use bkpr_mobile_core::chat_reader::ChatTarget;
use bkpr_mobile_core::push::{
    self, Completion, DISTRIBUTOR_ICON, Job, LoadEndpoint, Notifications, PushPlatform, PushTap,
    PushView, TAP_UNAVAILABLE, TAP_WHILE_EDITING, TAP_WORKSPACE_UNAVAILABLE, Target,
};
use rune::Pixels;
use std::sync::Arc;

/// One installed distributor the user may pair with.
#[derive(Clone)]
pub struct Distributor {
    /// Android package name.
    pub id: String,
    /// Application label.
    pub label: String,
    /// Launcher icon.
    pub icon: Option<Pixels>,
}

/// One exact paired device whose revocation the user is asked to confirm.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revoking {
    /// Remote ID.
    pub host: String,
    /// Destination ID.
    pub destination: String,
    /// Exact generation.
    pub generation: u64,
}

/// The notification section of Settings and the alert being opened.
#[derive(Default)]
pub struct Push {
    state: Notifications,
    load: Option<Arc<LoadEndpoint>>,
    /// Texts and controls to present.
    pub view: PushView,
    /// Installed distributors.
    pub distributors: Vec<Distributor>,
    shown: Option<Arc<[push::PushDistributor]>>,
    /// The remote whose distributor list is open.
    pub pairing: Option<String>,
    /// Whether the advanced pairing options are open.
    pub advanced: bool,
    /// The open revocation confirmation.
    pub revoking: Option<Revoking>,
    /// Notice on Home if a session opened solely for an alert later retires.
    pub notice: String,
    alert: Option<Alert>,
    reveal_workspace: Option<(Occurrence, String)>,
    poll: u64,
}

struct Alert {
    id: Occurrence,
    stage: Stage,
}

enum Stage {
    Pending(PushTap),
    Verify {
        host: String,
        profile: HostProfile,
        cancel: Cancellation,
    },
    Chat {
        host: String,
        chat: Occurrence,
    },
}

impl Push {
    /// Close every disclosure, as leaving Settings does.
    pub(crate) fn close(&mut self) {
        self.pairing = None;
        self.advanced = false;
        self.revoking = None;
    }

    fn publish(&mut self) {
        // Without a connector the section keeps what its host platform said about it.
        if !self.state.supported() {
            return;
        }
        self.view = self.state.view();
        let distributors = self.state.distributors();
        if !self
            .shown
            .as_ref()
            .is_some_and(|shown| Arc::ptr_eq(shown, distributors))
        {
            self.shown = Some(distributors.clone());
            self.distributors = distributors
                .iter()
                .map(|distributor| Distributor {
                    id: distributor.id.clone(),
                    label: distributor.label.clone(),
                    icon: distributor.icon.as_deref().map(|icon| {
                        Pixels::from_rgba(DISTRIBUTOR_ICON, DISTRIBUTOR_ICON, straight_alpha(icon))
                    }),
                })
                .collect();
        }
    }
}

/// Rune takes straight-alpha pixels; Android draws premultiplied ones.
fn straight_alpha(premultiplied: &[u8]) -> Vec<u8> {
    let mut pixels = premultiplied.to_vec();
    for pixel in pixels.as_chunks_mut::<4>().0 {
        let alpha = u16::from(pixel[3]);
        if alpha != 0 && alpha != 255 {
            for channel in &mut pixel[..3] {
                *channel = (u16::from(*channel) * 255 / alpha).min(255) as u8;
            }
        }
    }
    pixels
}

impl Model {
    /// Serve notifications through the device's connector. `load` resolves a saved remote under
    /// the current device key; it blocks and runs with the pairing jobs.
    pub fn configure_push(&mut self, platform: Arc<dyn PushPlatform>, load: Arc<LoadEndpoint>) {
        self.push.state.configure(platform);
        self.push.load = Some(load);
        self.push.publish();
    }

    /// Show the section, but only `status`: this device's connector could not be started.
    pub fn push_unavailable(&mut self, status: &'static str) {
        self.push.view = PushView {
            supported: true,
            status,
            ..PushView::default()
        };
    }

    /// Remotes this device may pair with, or `None` until the device key and remotes are read.
    pub(crate) fn push_targets(&self) -> Option<Vec<Target>> {
        let load = self.push.load.as_ref()?;
        let credential = self.credential()?;
        self.hosts_loaded.then(|| {
            self.remotes
                .iter()
                .filter(|remote| remote.host.verified())
                .filter_map(|remote| remote.host.saved.clone())
                .map(|saved| Target::new(saved, credential.clone(), load.clone()))
                .collect()
        })
    }

    /// Bring the pairing state up to date with the client before asking it for work.
    fn with_push<T>(&mut self, action: impl FnOnce(&mut Notifications) -> T) -> T {
        let targets = self.push_targets();
        self.push.state.set_available(self.foreground);
        self.push.state.set_targets(targets);
        action(&mut self.push.state)
    }

    fn run_push(&mut self, job: Option<Job>) {
        if let Some(job) = job {
            self.send(Command::Push(job));
        }
        self.push.publish();
        self.push.poll = 0;
        if self.page == Page::Settings
            && let Some(host) = self.push.state.pairing_host().map(str::to_owned)
        {
            let generation = self.next();
            self.push.poll = generation;
            self.send(Command::PollPairing { host, generation });
        }
    }

    /// The device connector changed, or the client can serve it again.
    pub fn push_changed(&mut self) {
        if self.push.state.supported() {
            let job = self.with_push(|push| {
                push.changed();
                push.advance()
            });
            self.run_push(job);
        }
    }

    /// The saved remotes changed.
    pub(crate) fn push_hosts_changed(&mut self) {
        self.with_push(Notifications::profiles_changed);
        self.push_changed();
    }

    /// A saved remote is being replaced or removed.
    pub(crate) fn push_host_invalid(&mut self, host: &str) {
        self.alert_host_invalid(host);
        self.with_push(|push| push.invalidate_host(host));
        self.send(Command::StopPush);
        self.push.publish();
    }

    /// Withdraw an activation of a removed or no longer authorized endpoint.
    pub(crate) fn alert_host_invalid(&mut self, host: &str) {
        if self
            .push
            .alert
            .as_ref()
            .is_some_and(|alert| match &alert.stage {
                Stage::Verify { host: current, .. } | Stage::Chat { host: current, .. } => {
                    current == host
                }
                Stage::Pending(_) => false,
            })
        {
            self.cancel_tap();
            self.show_toast(TAP_UNAVAILABLE);
        }
    }

    /// The device key changed; `retired` were paired under the previous one.
    pub(crate) fn push_identity_changed(&mut self, retired: Vec<Target>) {
        if self
            .push
            .alert
            .as_ref()
            .is_some_and(|alert| !matches!(alert.stage, Stage::Pending(_)))
        {
            self.cancel_tap();
            self.show_toast(TAP_UNAVAILABLE);
        }
        if self.push.state.supported() {
            self.push.state.invalidate_identity(retired);
            self.send(Command::StopPush);
        }
    }

    /// Stop pairing work because the client leaves the foreground.
    pub(crate) fn pause_push(&mut self) {
        self.cancel_tap();
        if !self.push.state.supported() {
            return;
        }
        self.push.poll = 0;
        self.push.state.pause();
        self.send(Command::StopPush);
        self.push.publish();
    }

    /// Apply a finished pairing job; `None` when it could not be performed at all.
    pub(crate) fn push_finished(&mut self, completion: Option<Completion>) {
        let job = self.with_push(|push| match completion {
            Some(completion) => push.complete(completion),
            None => {
                push.abandon();
                None
            }
        });
        self.run_push(job);
    }

    pub(crate) fn pairing_due(&mut self, host: &str, generation: u64) {
        if generation == self.push.poll {
            self.settings_push(|push| push.poll_pairing(host));
        }
    }

    /// Start work requested from the visible Settings page.
    fn settings_push(&mut self, request: impl FnOnce(&mut Notifications) -> Option<Job>) {
        if self.page == Page::Settings {
            let job = self.with_push(request);
            self.run_push(job);
        }
    }

    /// Open the store page of a push distributor.
    pub fn open_distributor_listing(&mut self) {
        self.send(Command::OpenDistributorListing);
    }

    /// Ask Android for notification permission.
    pub fn allow_notifications(&mut self) {
        self.settings_push(Notifications::request_permission);
    }

    /// Read a remote's paired devices.
    pub fn list_devices(&mut self, host: &str) {
        self.settings_push(|push| push.list(host));
    }

    /// Open or close a remote's distributor list.
    pub fn toggle_pairing(&mut self, host: &str) {
        let open = self.push.pairing.as_deref() != Some(host);
        self.push.close();
        self.push.pairing = open.then(|| host.to_owned());
    }

    /// Open or close the advanced pairing options.
    pub fn toggle_pairing_options(&mut self) {
        self.push.advanced = !self.push.advanced;
    }

    /// Pair with a remote through `distributor`. `networks` are private address ranges its host
    /// may deliver to.
    pub fn pair(&mut self, host: &str, distributor: &str, networks: &str) {
        self.settings_push(|push| push.pair(host, distributor, networks));
    }

    /// Ask to confirm revoking one paired device, or close that question.
    pub fn confirm_revoke(&mut self, revoking: Option<Revoking>) {
        self.push.close();
        self.push.revoking = revoking;
    }

    /// Revoke the device whose confirmation is open.
    pub fn revoke(&mut self) {
        if let Some(revoking) = self.push.revoking.take() {
            self.settings_push(|push| {
                push.revoke(&revoking.host, &revoking.destination, revoking.generation)
            });
        }
    }

    /// The activation covering the ordinary route while its target is resolved.
    pub(crate) fn alert_opening(&self) -> Option<Occurrence> {
        self.push.alert.as_ref().map(|alert| alert.id)
    }

    /// Take the workspace to reveal, only in the visit the alert installed.
    pub(crate) fn take_alert_workspace(&mut self) -> Option<String> {
        let (id, workspace) = self.push.reveal_workspace.take()?;
        (self.page == Page::Workspaces && self.visit().is_some_and(|visit| visit.occurrence == id))
            .then_some(workspace)
    }

    /// Start or replace an explicit activation without navigating to a provisional page.
    pub(crate) fn open_tap(&mut self, tap: PushTap) {
        self.cancel_tap();
        if self.page == Page::Profile {
            self.show_toast(TAP_WHILE_EDITING);
            return;
        }
        if self.creating() || self.answering_prompt() {
            self.show_toast("Finish the current request and tap the notification again.");
            return;
        }
        if self.page == Page::Chat
            && let Some(chat) = &mut self.chat
        {
            chat.finish_word();
        }
        self.push.alert = Some(Alert {
            id: Occurrence::fresh(),
            stage: Stage::Pending(tap),
        });
        self.advance_alert();
    }

    /// Stop the exact activation, leaving its old route or the verified chat's parent.
    pub(crate) fn cancel_tap(&mut self) -> bool {
        let Some(alert) = self.push.alert.take() else {
            return false;
        };
        match alert.stage {
            Stage::Verify { cancel, .. } => cancel.cancel(),
            Stage::Chat { chat, .. } if self.shows_alert_chat(chat) => {
                self.leave_page();
                if self.foreground {
                    self.show_overview();
                } else {
                    self.page = Page::Workspaces;
                }
            }
            Stage::Pending(_) | Stage::Chat { .. } => {}
        }
        true
    }

    fn shows_alert_chat(&self, chat: Occurrence) -> bool {
        self.page == Page::Chat
            && self
                .chat
                .as_ref()
                .is_some_and(|shown| shown.occurrence == chat)
    }

    /// Run pending verification once setup is ready, or reveal the exact chat after positioning.
    pub(crate) fn advance_alert(&mut self) {
        let Some(alert) = &self.push.alert else {
            return;
        };
        match &alert.stage {
            Stage::Pending(_) => {
                if !self.foreground
                    || !self.hosts_loaded
                    || matches!(self.key, Load::Idle | Load::Loading)
                {
                    return;
                }
                let Some(Alert {
                    id,
                    stage: Stage::Pending(tap),
                }) = self.push.alert.take()
                else {
                    unreachable!("pending tap")
                };
                if let Some(job) = self.with_push(|push| push.verify_tap(tap)) {
                    let cancel = self.watch_alert_verification(id, job.host());
                    self.send(Command::VerifyAlert { id, job, cancel });
                } else {
                    self.show_toast(TAP_UNAVAILABLE);
                }
            }
            Stage::Verify { .. } => {}
            Stage::Chat { chat, .. } => {
                let Some(chat) = self.chat.as_ref().filter(|_| self.shows_alert_chat(*chat)) else {
                    self.push.alert = None;
                    self.show_toast(TAP_UNAVAILABLE);
                    return;
                };
                if let Some((failure, _)) = chat.reader.failure() {
                    if !chat.reader.history.loaded {
                        let failure = failure.to_owned();
                        self.cancel_tap();
                        self.show_toast(failure);
                    } else {
                        // This is the exact channel. Its existing status shows the lookup failure.
                        self.push.alert = None;
                    }
                } else if chat.live()
                    && chat.reader.history.loaded
                    && chat.reader.target.is_none()
                    && chat.reader.message_target.is_none()
                {
                    self.push.alert = None;
                }
            }
        }
    }

    fn watch_alert_verification(&mut self, id: Occurrence, host: &str) -> Cancellation {
        let profile = self
            .remote(host)
            .expect("known alert host")
            .host
            .profile
            .clone();
        let cancel = Cancellation::new();
        self.push.alert = Some(Alert {
            id,
            stage: Stage::Verify {
                host: host.to_owned(),
                profile,
                cancel: cancel.clone(),
            },
        });
        cancel
    }

    /// Ignore an activation result unless it still belongs to the current foreground request.
    pub(crate) fn alert_verified(&mut self, id: Occurrence, result: Result<push::Visit, String>) {
        let Some(Alert {
            stage: Stage::Verify { host, profile, .. },
            ..
        }) = self
            .push
            .alert
            .as_ref()
            .filter(|alert| self.foreground && alert.id == id)
        else {
            return;
        };
        let same_endpoint = self
            .remote(host)
            .is_some_and(|remote| remote.host.profile == *profile);
        let same_host = result.as_ref().is_ok_and(|visit| visit.host == *host);
        self.push.alert = None;
        match result {
            Ok(visit) if same_host && same_endpoint => self.open_alert(id, visit),
            Ok(_) => self.show_toast(TAP_UNAVAILABLE),
            Err(notice) => self.show_toast(notice),
        }
    }

    /// Visit the verified session of an alert, on its message or workspace.
    fn open_alert(&mut self, id: Occurrence, visit: push::Visit) {
        let push::Visit {
            host,
            endpoint,
            sessions,
            panes,
            destination,
        } = visit;
        let generation = self.next();
        let session = sessions
            .iter()
            .find(|session| session.session_id == panes.session.session_id)
            .cloned();
        let Some(session) = session.filter(|_| self.remote(&host).is_some()) else {
            self.show_toast(TAP_UNAVAILABLE);
            return;
        };
        self.leave_for_alert(&host);
        let remote = self.remote_mut(&host).expect("alert host still saved");
        let adopted = !remote.connected();
        if adopted {
            remote.adopt(generation);
        }
        remote.replace_sessions(sessions);
        if adopted {
            self.end_connection(&host);
            self.send(Command::Adopt {
                remote: host.clone(),
                endpoint,
            });
        }
        self.refresh_approvals(&host);
        self.push.notice.clear();
        let workspace = destination.workspace_id();
        let exists = workspace.is_none_or(|id| {
            panes
                .workspaces
                .iter()
                .any(|workspace| workspace.workspace_id == id)
        });
        let mut entry = self
            .take_visit(&host, &session.session_id)
            .unwrap_or_else(|| Visit::new(&host, session.clone()));
        entry.session = session;
        entry.show_catalog(panes);
        entry.status = (!exists).then(|| TAP_WORKSPACE_UNAVAILABLE.to_owned());
        entry
            .expanded
            .extend(workspace.filter(|_| exists).map(str::to_owned));
        self.show_visit(entry);
        self.reconcile_chats(&host);
        match destination {
            NotificationDestination::Chat {
                workspace_id,
                channel_id,
                message_id,
                sequence,
            } if exists => {
                self.open_chat_at(
                    &workspace_id,
                    Some(ChatTarget {
                        channel_id: channel_id.0,
                        message_id: message_id.0,
                        sequence,
                    }),
                );
                if let Some(chat) = self.chat.as_ref().filter(|_| self.page == Page::Chat) {
                    self.push.alert = Some(Alert {
                        id,
                        stage: Stage::Chat {
                            host,
                            chat: chat.occurrence,
                        },
                    });
                }
            }
            NotificationDestination::Workspace { workspace_id } => {
                self.push.reveal_workspace = workspace_id
                    .filter(|_| exists)
                    .zip(self.visit().map(|visit| visit.occurrence))
                    .map(|(workspace, id)| (id, workspace));
                self.start_usage();
            }
            NotificationDestination::Chat { .. } => self.start_usage(),
        }
    }

    /// Close the connection a visited alert opened to a remote that is switched off.
    pub(crate) fn end_alert_visits(&mut self, keep: Option<&str>) {
        let visited: Vec<String> = self
            .remotes
            .iter_mut()
            .filter_map(|remote| {
                if keep == Some(remote.id())
                    || !std::mem::take(&mut remote.visiting)
                    || remote.enabled
                {
                    return None;
                }
                Some(remote.id().to_owned())
            })
            .collect();
        if visited.is_empty() {
            return;
        }
        for remote in visited {
            self.visits.retain(|visit| visit.remote != remote);
            self.disconnect(&remote);
        }
        self.reconcile_approvals();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::model::{Conn, Event, Fault, FaultKind};
    use crate::{demo, fixtures};
    use bkpr_foreground_transport::{ChannelId, Endpoint, UserIdentity};
    use bkpr_protocol::channels::MessageId;

    /// A demo model on Home whose remote is switched off, and a verified visit of it.
    pub(crate) fn alert(workspace: &str) -> (Model, push::Visit) {
        let mut model = demo::model();
        for event in model.take_commands().into_iter().flat_map(demo::answer) {
            model.apply(event);
        }
        let remote = model.remote_mut(demo::HOST).expect("remote");
        remote.enabled = false;
        remote.conn = Conn::Off;
        remote.sessions = None;
        model.take_commands();
        let (config, pin) = fixtures::host().profile.endpoint().expect("endpoint");
        let visit = push::Visit {
            host: demo::HOST.into(),
            endpoint: Arc::new(Endpoint {
                config,
                pin,
                identity: UserIdentity::ed25519_file_pinned("/nonexistent".into(), String::new()),
            }),
            sessions: fixtures::sessions(),
            panes: fixtures::catalog(),
            destination: NotificationDestination::Chat {
                workspace_id: workspace.into(),
                channel_id: ChannelId("desk".into()),
                message_id: MessageId("message".into()),
                sequence: 7,
            },
        };
        (model, visit)
    }

    pub(crate) fn verifying(model: &mut Model) -> (Occurrence, Cancellation) {
        model.cancel_tap();
        let id = Occurrence::fresh();
        let cancel = model.watch_alert_verification(id, demo::HOST);
        (id, cancel)
    }

    fn names(model: &mut Model) -> Vec<String> {
        model.take_commands().iter().map(Command::summary).collect()
    }

    #[test]
    fn an_alert_visits_a_switched_off_host_and_closes_it_again() {
        let (mut model, visit) = alert("workspace-rune");
        model.open_alert(Occurrence::fresh(), visit);
        assert_eq!(model.page, Page::Chat);
        let adopt = format!("adopt verified endpoint of {}", demo::HOST);
        assert_eq!(names(&mut model).first(), Some(&adopt));
        assert!(!model.remote(demo::HOST).expect("remote").enabled);
        // Changing the saved hosts meanwhile must not end the visit.
        model.reconcile();
        assert!(model.remote(demo::HOST).expect("remote").connected());
        model.back();
        model.back();
        assert_eq!(model.page, Page::Home);
        assert!(!model.remote(demo::HOST).expect("remote").connected());
        assert!(
            model
                .take_commands()
                .iter()
                .any(|command| matches!(command, Command::Disconnect(id) if id == demo::HOST))
        );
    }

    #[test]
    fn an_alert_catalog_supersedes_a_pending_manage_refresh() {
        let (mut model, visit) = alert("workspace-rune");
        model.open_alert(Occurrence::fresh(), visit);
        model.remote_mut(demo::HOST).unwrap().enabled = true;
        model.go_home();
        model.open_manage();
        let generation = model
            .take_commands()
            .into_iter()
            .find_map(|command| match command {
                Command::ListSessions { generation, .. } => Some(generation),
                _ => None,
            })
            .expect("Manage refresh");
        let (_, new_visit) = alert("workspace-rune");
        model.open_alert(Occurrence::fresh(), new_visit);
        assert!(
            !model
                .take_commands()
                .iter()
                .any(|command| matches!(command, Command::Adopt { .. }))
        );
        model.apply(Event::Sessions {
            remote: demo::HOST.into(),
            generation,
            result: Err(Fault {
                message: "old refusal".into(),
                kind: FaultKind::SessionList,
            }),
        });
        let remote = model.remote(demo::HOST).unwrap();
        assert!(remote.session_refresh_error.is_none());
        assert!(!remote.refreshing_sessions);

        model.go_home();
        model.open_manage();
        assert!(model.take_commands().iter().any(|command| {
            matches!(command, Command::ListSessions { generation: new, .. } if *new != generation)
        }));
    }

    #[test]
    fn an_alert_of_a_closed_workspace_opens_the_session_and_says_so() {
        let (mut model, visit) = alert("gone");
        model.open_alert(Occurrence::fresh(), visit);
        assert_eq!(model.page, Page::Workspaces);
        assert_eq!(
            model.visit().and_then(|visit| visit.status.as_deref()),
            Some(TAP_WORKSPACE_UNAVAILABLE)
        );
    }

    #[test]
    fn an_alert_watches_the_usage_of_the_runtime_it_verified() {
        for (instance, kept) in [("instance-1", true), ("instance-2", false)] {
            let (mut model, mut visit) = alert("workspace-rune");
            visit.destination = NotificationDestination::Workspace { workspace_id: None };
            let mut shown = Visit::new(demo::HOST, visit.sessions[0].clone());
            shown.show_catalog(fixtures::catalog());
            model.show_visit(shown);
            model.start_usage();
            model.receive_usage(fixtures::usage(crate::chat::now_ms()));
            model.go_home();
            model.take_commands();
            visit.panes.session.session_instance_id = instance.into();
            let verified = visit.panes.session.clone();
            model.open_alert(Occurrence::fresh(), visit);
            let watched = (model.take_commands().into_iter()).find_map(|command| match command {
                Command::WatchUsage { session, .. } => Some(session),
                _ => None,
            });
            assert_eq!(watched, Some(verified));
            let usage = &model.visit().expect("visit").usage;
            assert_eq!(usage.projection.is_some(), kept);
        }
    }

    #[test]
    fn a_refusal_after_an_alert_shows_on_home_and_leaves_no_connection() {
        let (mut model, visit) = alert("gone");
        model.open_alert(Occurrence::fresh(), visit);
        // Coming back to the app reads the session again.
        model.set_foreground(false);
        model.set_foreground(true);
        for event in model.take_commands().into_iter().flat_map(demo::answer) {
            model.apply(event);
        }
        let read = (model.take_commands().into_iter()).find_map(|command| match command {
            Command::OpenSession { generation, .. } => Some(generation),
            _ => None,
        });
        let generation = read.expect("read");
        model.apply(Event::Catalog {
            generation,
            result: Err(Fault {
                message: "Session refused".into(),
                kind: FaultKind::Refused,
            }),
        });
        assert_eq!(model.page, Page::Home);
        assert_eq!(model.push.notice, "Session refused");
        let remote = model.remote(demo::HOST).expect("remote");
        assert!(!remote.connected() && remote.summaries.is_empty());
        let commands = model.take_commands();
        let ends =
            |command: &Command| matches!(command, Command::Disconnect(id) if id == demo::HOST);
        assert!(commands.iter().any(ends));
        assert!(!(commands.iter()).any(|command| matches!(command, Command::Connect { .. })));
    }

    #[test]
    fn every_alert_visit_watches_for_approvals() {
        let (mut model, first) = alert("workspace-rune");
        model.reconcile_approvals();
        let (_, second) = alert("workspace-rune");
        for visit in [first, second] {
            model.take_commands();
            model.open_alert(Occurrence::fresh(), visit);
            let commands = model.take_commands();
            let position = |wanted: fn(&Command) -> bool| commands.iter().position(wanted);
            let adopted = position(|command| matches!(command, Command::Adopt { .. }));
            let watched = position(|command| matches!(command, Command::WatchApprovals { .. }));
            assert!(adopted.is_some() && adopted < watched);
            model.go_home();
        }
    }

    #[test]
    fn premultiplied_icons_become_straight_alpha() {
        assert_eq!(
            straight_alpha(&[64, 0, 128, 128, 9, 9, 9, 255, 0, 0, 0, 0]),
            [127, 0, 255, 128, 9, 9, 9, 255, 0, 0, 0, 0]
        );
    }

    /// A tapped alert of a connector this installation does not know.
    pub(crate) fn unknown_tap() -> PushTap {
        PushTap {
            instance: "unknown".into(),
            store_id: "store".into(),
            session_id: "session".into(),
            notification_id: "notification".into(),
            destination: None,
            workspace_id: None,
            channel_id: None,
            message_id: None,
            sequence: None,
        }
    }

    #[test]
    fn a_tap_that_opens_nothing_says_why() {
        let (mut model, _) = alert("workspace-rune");
        model.open_tap(unknown_tap());
        assert_eq!(model.page, Page::Home);
        assert_eq!(model.toast().map(|(_, text)| text), Some(TAP_UNAVAILABLE));

        model.page = Page::Profile;
        model.open_tap(unknown_tap());
        assert_eq!(model.page, Page::Profile, "the unsaved form was left");
        assert_eq!(model.toast().map(|(_, text)| text), Some(TAP_WHILE_EDITING));
    }

    #[test]
    fn alert_verification_failure_keeps_the_current_route() {
        let (mut model, _) = alert("workspace-rune");
        model.open_settings();
        let (id, _) = verifying(&mut model);
        model.apply(Event::AlertVerified(id, Err(TAP_UNAVAILABLE.into())));
        assert_eq!(model.page, Page::Settings);
        assert!(model.alert_opening().is_none());
        assert_eq!(model.toast().map(|(_, text)| text), Some(TAP_UNAVAILABLE));
    }

    #[test]
    fn an_alert_waits_for_foreground_and_setup() {
        let mut model = Model::new();
        model.load_setup();
        let setup = model.take_commands();
        model.set_foreground(false);
        model.apply(Event::NotificationTapped(unknown_tap()));
        let loading = model
            .alert_opening()
            .expect("activation retained during setup");
        for event in setup.into_iter().flat_map(demo::answer) {
            model.apply(event);
        }
        assert_eq!(model.alert_opening(), Some(loading));
        model.set_foreground(true);
        assert!(model.alert_opening().is_none());
        assert_eq!(model.toast().map(|(_, text)| text), Some(TAP_UNAVAILABLE));
    }

    #[test]
    fn an_alert_cannot_arrive_after_back_background_or_endpoint_replacement() {
        let retire: [fn(&mut Model); 3] = [
            |model| {
                assert!(model.back());
            },
            |model| model.set_foreground(false),
            |model| model.push_host_invalid(demo::HOST),
        ];
        for retire in retire {
            let (mut model, visit) = alert("workspace-rune");
            let (id, cancel) = verifying(&mut model);
            retire(&mut model);
            assert!(cancel.is_cancelled());
            model.apply(Event::AlertVerified(id, Ok(visit)));
            assert!(model.alert_opening().is_none());
            assert_eq!(model.page, Page::Home);
            assert!(!model.remote(demo::HOST).unwrap().connected());
        }
    }

    #[test]
    fn a_verified_alert_replaces_a_password_visit_without_reusing_its_catalog() {
        let (mut model, visit) = alert("workspace-rune");
        let remote = model.remote_mut(demo::HOST).unwrap();
        remote.conn = Conn::Connected;
        remote.password_visit = true;
        remote.sessions = Some(fixtures::sessions());
        let mut previous = Visit::new(demo::HOST, visit.sessions[0].clone());
        previous.show_catalog(fixtures::catalog());
        previous.expanded.insert("workspace-docs".into());
        model.show_visit(previous);
        let (id, _) = verifying(&mut model);
        model.apply(Event::AlertVerified(id, Ok(visit)));
        let commands = model.take_commands();
        let disconnect = commands
            .iter()
            .position(|c| matches!(c, Command::Disconnect(_)))
            .unwrap();
        let adopt = commands
            .iter()
            .position(|c| matches!(c, Command::Adopt { .. }))
            .unwrap();
        assert!(disconnect < adopt);
        assert!(!model.remote(demo::HOST).unwrap().password_visit);
        assert!(!model.visit().unwrap().expanded.contains("workspace-docs"));
        assert!(!model.chat.as_ref().unwrap().password_visit);
    }

    #[test]
    fn a_pane_alert_opens_its_workspace() {
        for (workspace, status) in [
            ("workspace-rune", None),
            ("gone", Some(TAP_WORKSPACE_UNAVAILABLE)),
        ] {
            let (mut model, mut visit) = alert(workspace);
            visit.destination = NotificationDestination::Workspace {
                workspace_id: Some(workspace.into()),
            };
            model.open_alert(Occurrence::fresh(), visit);
            assert_eq!(model.page, Page::Workspaces);
            let visit = model.visit().expect("visit");
            assert_eq!(visit.status.as_deref(), status);
            assert_eq!(visit.expanded.contains(workspace), status.is_none());
        }
    }
}
