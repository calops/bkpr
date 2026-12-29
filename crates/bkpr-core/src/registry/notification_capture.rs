use super::*;
use crate::channels::{AttentionWaker, deliver_channel_attention};
use crate::notifications::{NotificationContent, NotificationObservation, NotificationService};
use bkpr_protocol::PaneNotificationSource;
use bkpr_terminal_engine::ProgramStatusView;
use crossbeam_channel::{Sender, TryRecvError, bounded, select_biased};
use std::thread::{self, JoinHandle};

#[derive(Default)]
pub(crate) struct Capture {
    last: Option<NotificationObservation>,
    pending_withdrawal: bool,
    trouble: Option<Trouble>,
}

/// The blocked or error report a launch last made, kept while its source reconnects.
#[derive(PartialEq, Eq)]
struct Trouble {
    launch_id: String,
    state: String,
    kind: Option<String>,
}

/// A managed agent's own report that it became blocked or failed.
pub(super) struct AgentTrouble {
    pub(super) workspace_id: String,
    pub(super) launch_id: String,
    pub(super) agent_name: String,
    pub(super) failed: bool,
    /// `permission`, `question` or `auth`, when reported.
    pub(super) kind: Option<String>,
    pub(super) observed_at_ms: u64,
}
impl Capture {
    pub(super) fn invalidate(&mut self) {
        self.pending_withdrawal = true;
    }
    pub(super) fn flush(&mut self, service: &NotificationService) {
        if self.pending_withdrawal {
            self.withdraw(service);
        }
    }
    pub(super) fn withdraw_launch(&mut self, service: &NotificationService, launch_id: &str) {
        if self
            .last
            .as_ref()
            .is_some_and(|last| last.source.launch_id.as_deref() == Some(launch_id))
        {
            self.withdraw(service);
        }
    }
    pub(super) fn withdraw(&mut self, service: &NotificationService) {
        self.pending_withdrawal = false;
        if let Some(mut previous) = self.last.take() {
            previous.state = None;
            previous.kind = None;
            previous.observed_at_ms = now_ms();
            service.observe(previous);
        }
    }
    /// Report a changed status, and return it if the agent now needs help.
    #[must_use]
    pub(super) fn publish(
        &mut self,
        service: &NotificationService,
        observation: NotificationObservation,
    ) -> Option<AgentTrouble> {
        self.flush(service);
        let trouble = self.trouble(&observation);
        if let Some(previous) = &self.last {
            if same_authority(&previous.source, &observation.source)
                && previous.state == observation.state
                && previous.kind == observation.kind
            {
                return trouble;
            }
            if !same_authority(&previous.source, &observation.source) {
                self.withdraw(service);
            }
        }
        self.last = Some(observation.clone());
        service.observe(observation);
        trouble
    }

    /// A withdrawn status isn't a recovery, so repeating it after that isn't a change.
    fn trouble(&mut self, observation: &NotificationObservation) -> Option<AgentTrouble> {
        let launch_id = observation.source.launch_id.as_ref()?;
        let state = observation.state.as_ref()?;
        if !matches!(state.as_str(), "blocked" | "error") {
            self.trouble = None;
            return None;
        }
        let current = Trouble {
            launch_id: launch_id.clone(),
            state: state.clone(),
            kind: observation.kind.clone(),
        };
        if self.trouble.as_ref() == Some(&current) {
            return None;
        }
        self.trouble = Some(current);
        Some(AgentTrouble {
            workspace_id: observation.source.workspace_id.clone()?,
            launch_id: launch_id.clone(),
            agent_name: observation.content.agent_name.clone()?,
            failed: state == "error",
            kind: observation.kind.clone(),
            observed_at_ms: observation.observed_at_ms,
        })
    }
}

fn same_authority(left: &PaneNotificationSource, right: &PaneNotificationSource) -> bool {
    left.session.session_id == right.session.session_id
        && left.session.session_instance_id == right.session.session_instance_id
        && left.session.daemon_id == right.session.daemon_id
        && left.pane_id == right.pane_id
        && left.harness == right.harness
        && left.process == right.process
        && left.launch_id == right.launch_id
        && left.binding_generation == right.binding_generation
}

pub(super) fn managed_authority(
    managed: Option<&ManagedHarness>,
) -> Option<(&str, Option<&NativeConversation>)> {
    managed.map(|managed| (managed.launch_id.as_str(), managed.conversation.as_ref()))
}

pub(super) struct Flush<'a> {
    registry: &'a Registry,
    pane: Pane,
}
impl<'a> Flush<'a> {
    pub(super) fn new(registry: &'a Registry, pane: Pane) -> Self {
        Self { registry, pane }
    }
}
impl Drop for Flush<'_> {
    fn drop(&mut self) {
        if let Some(service) = self.registry.inner.notifications.get() {
            self.pane
                .shared
                .notification_capture
                .lock()
                .unwrap()
                .flush(service);
        }
    }
}

/// One scheduler per host, not one worker (or retained Registry) per session.
/// The channel databases are the durable work list. Scans stream session roots
/// one at a time; an empty pass sleeps until another committed attention post.
pub(crate) struct ChannelAttentionWorker {
    wake: AttentionWaker,
    running: Mutex<Option<(Sender<()>, JoinHandle<()>)>>,
}

enum AttentionScope {
    Host(PathBuf),
    Single(PathBuf),
}

impl ChannelAttentionWorker {
    pub(crate) fn host(sessions_root: PathBuf, service: NotificationService) -> Result<Self> {
        Self::start(AttentionScope::Host(sessions_root), service)
    }

    fn start(scope: AttentionScope, service: NotificationService) -> Result<Self> {
        let (roots, woken) = bounded::<Arc<Path>>(64);
        let (overflow, rescanning) = bounded(1);
        let (stop, stopped) = bounded(0);
        let worker = thread::Builder::new()
            .name("bkpr-channel-attention".into())
            .spawn(move || {
                let cancelled = || stopped.try_recv() == Err(TryRecvError::Disconnected);
                let mut host_retry_at = 0;
                let mut next = scope.scan(&service, &mut host_retry_at, &cancelled);
                loop {
                    let deadline = next.map_or_else(crossbeam_channel::never, |at| {
                        crossbeam_channel::after(Duration::from_millis(at.saturating_sub(now_ms())))
                    });
                    select_biased! {
                        recv(stopped) -> _ => break,
                        recv(deadline) -> _ => {
                            next = scope.scan(&service, &mut host_retry_at, &cancelled);
                        },
                        recv(rescanning) -> _ => {
                            next = scope.scan(&service, &mut host_retry_at, &cancelled);
                        },
                        recv(woken) -> root => match root {
                            Ok(root) => {
                                let at = scope.scan_woken(
                                    &root,
                                    &service,
                                    &mut host_retry_at,
                                    &cancelled,
                                );
                                next = next.into_iter().chain(at).min();
                            }
                            Err(_) => break,
                        },
                    }
                }
            })?;
        Ok(Self {
            wake: AttentionWaker { roots, overflow },
            running: Mutex::new(Some((stop, worker))),
        })
    }

    pub(crate) fn stop(&self) {
        let mut running = self.running.lock().unwrap();
        let Some((stop, worker)) = running.take() else {
            return;
        };
        drop(stop);
        let _ = worker.join();
    }
}

impl Drop for ChannelAttentionWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn scan_attention_root(
    root: &Path,
    key: Option<&str>,
    service: &NotificationService,
    host_retry_at: &mut u64,
    cancelled: &impl Fn() -> bool,
) -> Option<u64> {
    match deliver_channel_attention(
        root,
        service,
        || sessions::legacy_attention_session(root, key),
        host_retry_at,
        cancelled,
    ) {
        Ok(at) => at,
        Err(error) if !cancelled() => {
            crate::diagnostics::record("channels.attention_store", None, "deferred");
            let transient = error
                .downcast_ref::<rusqlite::Error>()
                .is_some_and(|error| {
                    matches!(
                        error.sqlite_error_code(),
                        Some(
                            rusqlite::ErrorCode::DatabaseBusy
                                | rusqlite::ErrorCode::DatabaseLocked
                                | rusqlite::ErrorCode::SystemIoFailure
                                | rusqlite::ErrorCode::DiskFull
                                | rusqlite::ErrorCode::CannotOpen
                        )
                    )
                });
            transient.then(|| now_ms().saturating_add(1_000))
        }
        Err(_) => None,
    }
}

impl AttentionScope {
    fn scan_woken(
        &self,
        root: &Path,
        service: &NotificationService,
        host_retry_at: &mut u64,
        cancelled: &impl Fn() -> bool,
    ) -> Option<u64> {
        let key = match self {
            Self::Host(sessions) => {
                if root.parent() != Some(sessions.as_path()) {
                    return None;
                }
                Some(root.file_name()?.to_str()?)
            }
            Self::Single(session) => {
                if root != session.as_path() {
                    return None;
                }
                None
            }
        };
        scan_attention_root(root, key, service, host_retry_at, cancelled)
    }

    fn scan(
        &self,
        service: &NotificationService,
        host_retry_at: &mut u64,
        cancelled: &impl Fn() -> bool,
    ) -> Option<u64> {
        match self {
            Self::Single(root) => {
                scan_attention_root(root, None, service, host_retry_at, cancelled)
            }
            Self::Host(sessions) => {
                let mut next = None;
                let entries = (|| -> Result<_> {
                    let meta = fs::symlink_metadata(sessions)?;
                    ensure!(
                        meta.is_dir()
                            && meta.uid() == rustix::process::geteuid().as_raw()
                            && meta.mode() & 0o077 == 0,
                        "unsafe host sessions root"
                    );
                    Ok(fs::read_dir(sessions)?)
                })();
                let Ok(entries) = entries else {
                    crate::diagnostics::record("channels.attention_scan", None, "unavailable");
                    return Some(now_ms().saturating_add(1_000));
                };
                for entry in entries {
                    if cancelled() {
                        break;
                    }
                    let Ok(entry) = entry else { continue };
                    let name = entry.file_name();
                    let Some(key) = name.to_str().filter(|key| {
                        key.len() == 64
                            && key
                                .bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    }) else {
                        continue;
                    };
                    if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                        let at = scan_attention_root(
                            &entry.path(),
                            Some(key),
                            service,
                            host_retry_at,
                            cancelled,
                        );
                        next = next.into_iter().chain(at).min();
                    }
                }
                next
            }
        }
    }
}

impl Registry {
    /// Attach the notification service before starting session panes.
    /// Rejects a second attachment or attachment after bootstrap has started.
    pub fn configure_notifications(&self, service: NotificationService) -> Result<()> {
        self.attach_notifications(service, None)
    }

    pub(crate) fn configure_host_notifications(
        &self,
        service: NotificationService,
        attention: &ChannelAttentionWorker,
    ) -> Result<()> {
        self.attach_notifications(service, Some(attention))
    }

    fn attach_notifications(
        &self,
        service: NotificationService,
        attention: Option<&ChannelAttentionWorker>,
    ) -> Result<()> {
        let state = self.inner.state.lock().unwrap();
        ensure!(
            !state.closing
                && !state.bootstrap_started
                && state.live.is_empty()
                && state.spawning == 0,
            "notifications must be configured before pane startup"
        );
        ensure!(
            self.inner.notifications.get().is_none(),
            "notifications already configured"
        );
        let attention = match attention {
            Some(attention) => attention,
            None => {
                let worker = ChannelAttentionWorker::start(
                    AttentionScope::Single(self.inner.root.clone()),
                    service.clone(),
                )?;
                assert!(self.inner.standalone_attention.set(worker).is_ok());
                self.inner.standalone_attention.get().unwrap()
            }
        };
        assert!(self.inner.notifications.set(service).is_ok());
        self.inner
            .channels
            .set_attention_waker(attention.wake.clone());
        Ok(())
    }

    /// Inspect or subscribe within this registry's exact persistent session scope.
    pub fn request_notifications(
        &self,
        request: NotificationRequest,
        is_connected: &dyn Fn() -> bool,
    ) -> Result<Payload> {
        self.inner
            .notifications
            .get()
            .context("notifications are not configured")?
            .request(request, Some(&self.inner.session.session_id), is_connected)
    }

    pub(super) fn install_notification_capture(&self, pane: &Pane) {
        if self.inner.notifications.get().is_none() {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        let shared = Arc::downgrade(&pane.shared);
        let _ = pane
            .shared
            .status_observer
            .set(Box::new(move |records, explicit| {
                let (Some(inner), Some(shared)) = (weak.upgrade(), shared.upgrade()) else {
                    return;
                };
                let Some(service) = inner.notifications.get() else {
                    return;
                };
                let mut capture = shared.notification_capture.lock().unwrap();
                let observation = {
                    let state = inner.state.lock().unwrap();
                    if state.closing
                        || shared.finished.load(std::sync::atomic::Ordering::Acquire)
                        || !state
                            .live
                            .get(&shared.pane_id)
                            .is_some_and(|pane| Arc::ptr_eq(&pane.shared, &shared))
                        || shared
                            .status_epoch
                            .load(std::sync::atomic::Ordering::Acquire)
                            != shared
                                .status_feed_epoch
                                .load(std::sync::atomic::Ordering::Acquire)
                    {
                        return;
                    }
                    let info = state.record.registry.panes.iter().find(|info| {
                        info.id == shared.pane_id && info.status == PaneStatus::Running
                    });
                    // Agent titles follow the established state -> agent state -> captures order.
                    // Resolve before taking captures so authenticated agent requests cannot invert it.
                    let agent_title = info
                        .and_then(|info| {
                            info.harness
                                .as_ref()
                                .and_then(|harness| harness.managed.as_ref())
                        })
                        .and_then(|managed| inner.agents.title(&managed.launch_id));
                    let captures = inner.captures.lock().unwrap();
                    let published = shared.published.lock().unwrap();
                    info.and_then(|info| {
                        let source = source(&inner.session, info, &published, &captures)?;
                        osc_observation(source, info, &captures, records, explicit, || {
                            let (workspace_name, window_name) = pane_label_names(
                                &state,
                                info.workspace_id.as_deref(),
                                info.window_id.as_deref(),
                            );
                            let explicit_label = explicit_pane_label(&state, info);
                            pane_content(
                                info,
                                explicit_label,
                                agent_title.as_deref(),
                                workspace_name.as_deref(),
                                window_name.as_deref(),
                            )
                        })
                    })
                };
                if let Some(observation) = observation
                    && let Some(trouble) = capture.publish(service, observation)
                {
                    inner.queue_agent_trouble(trouble);
                }
            }));
    }

    pub(super) fn withdraw_notifications(&self, pane: &Pane) {
        if let Some(service) = self.inner.notifications.get() {
            pane.shared
                .notification_capture
                .lock()
                .unwrap()
                .withdraw(service);
        }
    }
}

pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

pub(super) fn source(
    session: &SessionInfo,
    info: &PaneInfo,
    published: &crate::Published,
    captures: &crate::harness::Captures,
) -> Option<PaneNotificationSource> {
    let harness = info.harness.as_ref()?;
    let process = published.program_identity.as_ref()?;
    if published.lifecycle != "running"
        || process.pid != harness.pid
        || process.birth != harness.birth
    {
        return None;
    }
    let (launch_id, binding_generation) = if let Some(managed) = &harness.managed {
        let launch = captures.launches.get(&managed.launch_id)?;
        if launch.grant.kind != harness.kind
            || launch.grant.pane_id != info.id
            || launch.managed.conversation != managed.conversation
            || !launch.control.is_valid()
        {
            return None;
        }
        (
            Some(managed.launch_id.clone()),
            Some(launch.binding_generation),
        )
    } else {
        (None, None)
    };
    Some(PaneNotificationSource {
        session: session.clone(),
        workspace_id: info.workspace_id.clone(),
        window_id: info.window_id.clone(),
        pane_id: info.id.clone(),
        harness: harness.kind,
        process: process.clone(),
        launch_id,
        binding_generation,
    })
}

pub(super) fn observation(
    source: PaneNotificationSource,
    status: Option<&ProgramStatus>,
    observed_at_ms: u64,
    content: NotificationContent,
) -> NotificationObservation {
    NotificationObservation {
        source,
        state: status.map(|status| status.state.clone()),
        kind: status
            .and_then(|status| status.kind.as_deref())
            .filter(|kind| matches!(*kind, "permission" | "question" | "auth"))
            .map(str::to_owned),
        observed_at_ms,
        content,
    }
}

pub(super) fn pane_label_names(
    state: &State,
    workspace_id: Option<&str>,
    window_id: Option<&str>,
) -> (Option<String>, Option<String>) {
    let workspace = workspace_id.and_then(|id| {
        state
            .record
            .registry
            .workspaces
            .iter()
            .find(|workspace| workspace.id == id)
    });
    let window = window_id.and_then(|id| {
        workspace.and_then(|workspace| {
            workspace
                .windows
                .iter()
                .find(|window| window.id == id)
                .map(|window| window.name.clone())
        })
    });
    (workspace.map(|workspace| workspace.name.clone()), window)
}

/// Resolve a bounded pane label without trusting arbitrary terminal titles.
///
/// Only an explicit pane label or the authenticated native launch title may
/// supply the agent name; otherwise the harness name is the honest fallback.
fn valid_label(title: &str, max_bytes: usize) -> Option<&str> {
    let title = title.trim();
    (!title.is_empty() && title.len() <= max_bytes && !title.chars().any(char::is_control))
        .then_some(title)
}

fn trusted_label<'a>(
    explicit_label: Option<&'a str>,
    authenticated_title: Option<&'a str>,
    max_bytes: usize,
) -> Option<&'a str> {
    explicit_label
        .and_then(|label| valid_label(label, max_bytes))
        .or_else(|| authenticated_title.and_then(|title| valid_label(title, max_bytes)))
}

pub(super) fn trusted_pane_label<'a>(
    explicit_label: Option<&'a str>,
    authenticated_title: Option<&'a str>,
) -> Option<&'a str> {
    trusted_label(
        explicit_label,
        authenticated_title,
        bkpr_protocol::channels::MAX_NAME_BYTES,
    )
}

pub(super) fn explicit_pane_title(automatic: bool, info: &PaneInfo) -> Option<&str> {
    (!automatic).then_some(info.title.as_str())
}

pub(super) fn explicit_pane_label<'a>(state: &State, info: &'a PaneInfo) -> Option<&'a str> {
    explicit_pane_title(state.record.automatic_titles.contains(&info.id), info)
}

pub(super) fn pane_content(
    info: &PaneInfo,
    explicit_label: Option<&str>,
    authenticated_title: Option<&str>,
    workspace_name: Option<&str>,
    window_name: Option<&str>,
) -> NotificationContent {
    let agent_name = trusted_label(explicit_label, authenticated_title, 256)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            info.harness
                .as_ref()
                .map(|harness| harness.kind.display_name().to_owned())
                .unwrap_or_else(|| "Terminal".into())
        });
    NotificationContent {
        workspace_name: workspace_name.map(str::to_owned),
        window_name: window_name.map(str::to_owned),
        agent_name: Some(agent_name),
        channel_name: None,
        message_text: None,
    }
}

fn osc_observation(
    source: PaneNotificationSource,
    info: &PaneInfo,
    captures: &crate::harness::Captures,
    records: ProgramStatusView<'_>,
    explicit: bool,
    content: impl FnOnce() -> NotificationContent,
) -> Option<NotificationObservation> {
    if let Some(launch_id) = &source.launch_id
        && let Some(channel) = captures.native_status.get(launch_id)
        && info
            .harness
            .as_ref()?
            .managed
            .as_ref()?
            .conversation
            .as_ref()
            == Some(&channel.binding)
        && channel.origin.is_valid()
        && channel.launch.is_valid()
        && channel.observation.is_some()
    {
        let status = channel.observation.as_ref().map(|report| &report.status);
        let content = if status.is_some_and(|status| status.state != "working") {
            content()
        } else {
            NotificationContent::default()
        };
        return Some(observation(source, status, now_ms(), content));
    }
    let status = explicit
        .then(|| super::capture::status_summary(source.harness, records.iter()))
        .flatten();
    let content = if status
        .as_ref()
        .is_some_and(|status| status.state != "working")
    {
        content()
    } else {
        NotificationContent::default()
    };
    Some(observation(source, status, now_ms(), content))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::{HarnessInfo, ManagedHarness, PaneInfo, PaneStatus};

    fn pane() -> PaneInfo {
        PaneInfo {
            id: "pane".into(),
            workspace_id: Some("workspace".into()),
            window_id: Some("window".into()),
            title: "Explicit agent".into(),
            status: PaneStatus::Running,
            exit_code: None,
            cwd: "/".into(),
            foreground_cwd: None,
            harness: Some(HarnessInfo {
                kind: bkpr_protocol::HarnessKind::Omp,
                pid: 1,
                birth: "birth".into(),
                cwd: "/".into(),
                launch_selector: None,
                durable_integration: None,
                integration_resolved: true,
                managed: None::<ManagedHarness>,
            }),
            harness_status: None,
            harness_status_changed_at_ms: None,
            project: None,
            home: "/".into(),
            isolated_environment: true,
        }
    }

    #[test]
    fn trouble_is_reported_once_until_the_agent_recovers() {
        let mut capture = Capture::default();
        let mut see = |launch: Option<&str>, state: Option<&str>, kind: Option<&str>| {
            capture
                .trouble(&NotificationObservation {
                    source: PaneNotificationSource {
                        session: SessionInfo {
                            daemon_id: "daemon".into(),
                            session_id: "session".into(),
                            session_instance_id: "instance".into(),
                            name: "session".into(),
                        },
                        workspace_id: Some("workspace".into()),
                        window_id: None,
                        pane_id: "pane".into(),
                        harness: bkpr_protocol::HarnessKind::Omp,
                        process: bkpr_protocol::ProcessIdentity {
                            pid: 1,
                            birth: "birth".into(),
                        },
                        launch_id: launch.map(str::to_owned),
                        binding_generation: Some(1),
                    },
                    state: state.map(str::to_owned),
                    kind: kind.map(str::to_owned),
                    observed_at_ms: 1,
                    content: NotificationContent {
                        agent_name: Some("agent".into()),
                        ..NotificationContent::default()
                    },
                })
                .map(|trouble| (trouble.failed, trouble.kind))
        };
        let permission = Some((false, Some("permission".to_owned())));
        let one = Some("one");
        assert_eq!(see(one, Some("working"), None), None);
        assert_eq!(see(one, Some("blocked"), Some("permission")), permission);
        assert_eq!(see(one, Some("blocked"), Some("permission")), None);
        // A lost source that comes back repeats the same status.
        assert_eq!(see(one, None, None), None);
        assert_eq!(see(one, Some("blocked"), Some("permission")), None);
        assert_eq!(see(one, Some("error"), None), Some((true, None)));
        assert_eq!(see(one, Some("working"), None), None);
        assert_eq!(see(one, Some("blocked"), Some("permission")), permission);
        assert_eq!(
            see(Some("two"), Some("blocked"), Some("permission")),
            permission
        );
        // A harness Bkpr didn't launch has no authenticated agent behind it.
        assert_eq!(see(None, Some("error"), None), None);
    }

    #[test]
    fn pane_content_uses_explicit_or_authenticated_title_never_automatic_terminal_text() {
        let info = pane();
        let content = pane_content(
            &info,
            Some("Explicit agent"),
            Some("Authenticated agent"),
            Some("Workspace"),
            Some("Window"),
        );
        assert_eq!(content.workspace_name.as_deref(), Some("Workspace"));
        assert_eq!(content.window_name.as_deref(), Some("Window"));
        assert_eq!(content.agent_name.as_deref(), Some("Explicit agent"));
        assert!(content.channel_name.is_none() && content.message_text.is_none());

        let content = pane_content(&info, None, Some("Authenticated agent"), None, None);
        assert_eq!(content.agent_name.as_deref(), Some("Authenticated agent"));
        assert!(content.workspace_name.is_none());

        let mut automatic = info.clone();
        automatic.title = "PRIVATE_PROMPT_MUST_NEVER_PUSH".into();
        let content = pane_content(
            &automatic,
            explicit_pane_title(true, &automatic),
            None,
            None,
            None,
        );
        assert_eq!(
            content.agent_name.as_deref(),
            Some(bkpr_protocol::HarnessKind::Omp.display_name())
        );
        assert!(
            !content
                .agent_name
                .as_deref()
                .unwrap()
                .contains("PRIVATE_PROMPT")
        );
        let content = pane_content(
            &automatic,
            explicit_pane_title(false, &automatic),
            None,
            None,
            None,
        );
        assert_eq!(
            content.agent_name.as_deref(),
            Some("PRIVATE_PROMPT_MUST_NEVER_PUSH")
        );

        let long = "x".repeat(bkpr_protocol::channels::MAX_NAME_BYTES + 1);
        let content = pane_content(&info, Some(&long), None, None, None);
        assert_eq!(content.agent_name.as_deref(), Some(long.as_str()));
    }
}
