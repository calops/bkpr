use super::inline_widget::{PROBE, Support};
use super::*;
use crate::attachments::SessionTarget;
use crate::transport::Lifecycle;
use bkpr_protocol::channels::{
    ChannelId, ChannelRequest, ChannelResponse, ChannelSummary, MAX_PAGE_LIMIT,
};
use bkpr_protocol::{ChannelNotificationSource, NotificationSource};
use std::{io, sync::Mutex};
use tokio_util::sync::CancellationToken;

const CONNECTION_WORKERS: usize = 8;
const REMOTE_CONNECTION_WORKERS: usize = 6;
const SESSION_SPINNER_FRAMES: &[char] = &[
    '\u{f0a9e}',
    '\u{f0a9f}',
    '\u{f0aa0}',
    '\u{f0aa1}',
    '\u{f0aa2}',
    '\u{f0aa3}',
    '\u{f0aa4}',
    '\u{f0aa5}',
];

#[derive(Clone)]
pub(super) enum SessionAction {
    Tree {
        target: crate::tree::Target,
        action: crate::keyguide::Action,
        size: Size,
        preserve_hover: bool,
    },
    CiRefresh {
        owner: crate::tree::Owner,
        target: bkpr_protocol::CiRefreshTarget,
    },
    Stop(crate::controller::SessionStopTarget),
}

pub(super) enum Attachment {
    Local(RegisteredClient),
    Remote(crate::remote::RemoteSession),
}
impl Attachment {
    fn endpoint(&self) -> Endpoint {
        match self {
            Self::Local(client) => client.endpoint().clone(),
            Self::Remote(session) => session.endpoint(),
        }
        .with_graphical_panes()
        .with_chat_panes()
    }
    fn info(&self) -> &SessionInfo {
        match self {
            Self::Local(client) => client.info(),
            Self::Remote(session) => session.info(),
        }
    }
    fn activate(&mut self, detach_others: bool, cancellation: &CancellationToken) -> Result<()> {
        match self {
            Self::Local(client) => client.activate_cancellable(detach_others, cancellation),
            Self::Remote(session) => session.activate_cancellable(detach_others, cancellation),
        }
    }
    pub(super) fn lifecycle(&mut self) -> Result<Lifecycle> {
        match self {
            Self::Local(client) => client.poll_lifecycle(),
            Self::Remote(session) => session.poll_lifecycle(),
        }
    }
    fn take_role_events(&mut self) -> transport::client_lifetime::RoleInvalidation {
        match self {
            Self::Local(client) => client.take_role_events(),
            Self::Remote(session) => session.take_role_events(),
        }
    }
    fn lifecycle_for_stop(&mut self, stopping: bool) -> Result<Lifecycle> {
        match self {
            Self::Remote(session) if stopping => session.poll_stopping_lifecycle(),
            _ => self.lifecycle(),
        }
    }
    fn lifetime_fd(&self) -> std::os::fd::RawFd {
        match self {
            Self::Local(client) => client.lifetime_fd(),
            Self::Remote(session) => session.lifetime_fd(),
        }
    }
    fn cancel(&mut self) {
        match self {
            Self::Local(client) => client.cancel(),
            Self::Remote(session) => session.cancel(),
        }
    }
    fn close_for_shutdown(&mut self) {
        match self {
            Self::Local(client) => client.close_for_shutdown(),
            Self::Remote(session) => session.close_for_shutdown(),
        }
    }
    pub(super) fn detach(&mut self) -> Result<()> {
        match self {
            Self::Local(client) => client.detach(),
            Self::Remote(session) => session.disconnect(),
        }
    }
}

struct Validated {
    owner: Attachment,
    defaults: SpawnDefaults,
}
struct Active {
    validated: Validated,
    registry: RegistrySnapshot,
    registry_pump: Pump<RegistryUpdate>,
    input: InputPump,
}
enum Admission {
    Validated(Box<Validated>),
    Active(Box<Active>),
}
struct Retirement {
    error: Option<String>,
}
struct Completion {
    attachment: usize,
    generation: u64,
    result: Result<Admission>,
}
impl Completion {
    fn from_job(completion: jobs::Completion<Admission>) -> Result<Self> {
        let (attachment, generation) = completion
            .key
            .split_once(':')
            .context("invalid connection job key")?;
        Ok(Self {
            attachment: attachment.parse()?,
            generation: generation.parse()?,
            result: completion.result,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum StopState {
    #[default]
    None,
    Pending,
    Finished,
}

struct PendingStop {
    target: crate::controller::SessionStopTarget,
    origin: crate::tree::Owner,
}

struct ChannelActivation {
    origin: crate::tree::Owner,
    origin_selection: u64,
    owner: crate::tree::Owner,
    target: ChannelNotificationSource,
    lookup: crate::observation::Observer<Option<ChannelSummary>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Queued,
    Connecting,
    Activating,
    Online,
    Offline,
    Rejected,
}
struct Session {
    target: SessionTarget,
    generation: u64,
    cancellation: CancellationToken,
    expected_session: Option<String>,
    identity: Option<SessionInfo>,
    owner: Option<Attachment>,
    app: Option<App>,
    reconnect_window: Option<DisplayedWindow>,
    registry: Option<Pump<RegistryUpdate>>,
    notifications: Option<crate::observation::Observer<bkpr_protocol::NotificationPage>>,
    catalog: Option<crate::observation::Observer<crate::catalog_updates::Update>>,
    usage: Option<crate::observation::Observer<bkpr_protocol::usage::UsageView>>,
    notifications_attempted: bool,
    phase: Phase,
    status: String,
    failures: u32,
    next_attempt: Option<Instant>,
    remote_bootstrap_pending: bool,
    initial_activation: bool,
    retiring: usize,
    present: bool,
    ever_active: bool,
    diagnostic: Option<diagnostics::DiagnosticId>,
    membership: Membership,
    presentation: Option<Arc<crate::tree::Session>>,
    stop: StopState,
    harness_hints: Arc<Mutex<crate::harness_hint::Seen>>,
}

impl Session {
    fn new(target: SessionTarget, now: Instant) -> Self {
        Self {
            remote_bootstrap_pending: matches!(&target, SessionTarget::Remote(_)),
            target,
            generation: 0,
            cancellation: CancellationToken::new(),
            expected_session: None,
            identity: None,
            owner: None,
            app: None,
            reconnect_window: None,
            registry: None,
            notifications: None,
            catalog: None,
            usage: None,
            notifications_attempted: false,
            phase: Phase::Queued,
            status: "queued".into(),
            failures: 0,
            next_attempt: Some(now),
            initial_activation: true,
            retiring: 0,
            present: true,
            ever_active: false,
            diagnostic: None,
            membership: Membership::default(),
            presentation: None,
            stop: StopState::None,
            harness_hints: Arc::new(Mutex::new(crate::harness_hint::Seen::default())),
        }
    }

    fn initial_controller(&mut self, registry: &RegistrySnapshot) -> Controller {
        Controller::with_displayed_window(registry, self.reconnect_window.take())
    }

    fn record_failure(&mut self, error: &anyhow::Error, now: Instant) -> diagnostics::Outcome {
        use crate::remote::RemoteIncompatibleBuild;

        let rejected =
            error.downcast_ref::<IdentityRejection>() == Some(&IdentityRejection::Replacement);
        let incompatible = error.downcast_ref::<RemoteIncompatibleBuild>();
        let auto_retry =
            !rejected && incompatible.is_none() && self.ever_active && self.stop == StopState::None;
        let outcome = diagnostics::Outcome::from_error(error);
        self.status = if rejected {
            "This name now belongs to a different session. Bkpr did not switch to it.".into()
        } else if let Some(incompatible) = incompatible {
            incompatible.to_string()
        } else if error.is::<crate::remote::RemoteSessionMissing>()
            && let SessionTarget::Remote(target) = &self.target
        {
            format!(
                "No running session named {} on {}.\nCheck the name or start the session there.",
                target.session_name, target.destination,
            )
        } else if matches!(self.target, SessionTarget::Remote(_)) {
            "Could not connect to the session over SSH.".into()
        } else {
            "Could not connect to the local session.".into()
        };
        if outcome == diagnostics::Outcome::Unknown {
            self.status
                .push_str("\nThe last operation may already have happened.");
        }
        self.status.push_str(match incompatible {
            Some(_) if outcome == diagnostics::Outcome::Unknown => {
                "\nCheck whether the session was created, then press R in Sessions to reconnect."
            }
            Some(RemoteIncompatibleBuild::Refused { .. }) => {
                "\nPress R in Sessions to reconnect to an existing session.\nRerun the original command to open a new session."
            }
            Some(RemoteIncompatibleBuild::LegacyHint { .. }) => {
                "\nPress R in Sessions to reconnect to an existing session."
            }
            None if auto_retry => "\nRetrying automatically. Press R in Sessions to retry now.",
            None if outcome == diagnostics::Outcome::Unknown
                && !self.ever_active
                && matches!(self.target, SessionTarget::Remote(_)) =>
            {
                "\nCheck the remote session, then press R in Sessions to reconnect."
            }
            None => "\nPress R in Sessions to retry.",
        });
        self.status.push_str("\nCtrl-b !  Details");
        self.phase = if rejected {
            Phase::Rejected
        } else {
            Phase::Offline
        };
        self.failures = self.failures.saturating_add(1);
        self.next_attempt = auto_retry.then(|| now + retry_delay(self.failures));
        outcome
    }

    fn queue_reconnect(&mut self, now: Instant) -> Result<()> {
        // Invalidate before worker admission: an old cancelled result must
        // never overwrite this queued user intent while workers are occupied.
        self.cancellation.cancel();
        self.generation = self
            .generation
            .checked_add(1)
            .context("session attempt generation exhausted")?;
        self.cancellation = CancellationToken::new();
        self.remote_bootstrap_pending = false;
        self.stop = StopState::None;
        self.phase = Phase::Queued;
        self.status.clear();
        self.next_attempt = Some(now);
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum PasteDestination {
    Pane,
    Composer,
    Ignore,
}

struct OfferOrigin {
    password: String,
    owner: TreeOwner,
    destination: PasteDestination,
}

/// One physical terminal; every native authority and asynchronous completion is
/// owned by exactly one attachment and one attempt generation. Admission uses
/// independent cancellable workers, never the shared management executor.
pub(super) struct Coordinator {
    sessions: Vec<Session>,
    selected: usize,
    activate_on_admission: Option<usize>,
    offline: App,
    options: Options,
    jobs: jobs::Scope<Background>,
    connections: Option<jobs::Jobs<Admission>>,
    spinner: Spinner,
    started: bool,
    pub(super) tree: Arc<Mutex<crate::tree::Tree>>,
    pub(super) toasts: Arc<Mutex<toast::ToastStack>>,
    diagnostics: Arc<Mutex<diagnostics::Store>>,
    tree_owner: Option<crate::tree::Owner>,
    release_owners: HashMap<String, (usize, u64)>,
    offer_origins: VecDeque<OfferOrigin>,
    presentation_dirty: bool,
    empty: EmptyMetadata,
    pointer_tombstone: bool,
    admissions: HashMap<(usize, u64), bool>,
    retirements: HashSet<(usize, u64)>,
    retirement_jobs: Option<jobs::Jobs<Retirement>>,
    desktop: crate::desktop::Desktop,
    notification_turn: usize,
    channel_activation: Option<ChannelActivation>,
    stops: HashMap<String, PendingStop>,
    stop_error: Option<anyhow::Error>,
    /// Widget programs on this computer, looked for once a terminal can show widgets.
    widgets: Support,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdentityRejection {
    Replacement,
    Alias,
}
impl std::fmt::Display for IdentityRejection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Replacement => {
                "target name now identifies a different logical session; refusing replacement"
            }
            Self::Alias => "target is an alias of an already admitted session",
        })
    }
}
impl std::error::Error for IdentityRejection {}

#[derive(Default)]
struct Membership {
    previous: Option<(usize, usize, usize)>,
}
impl Membership {
    fn observe(&mut self, registry: &RegistrySnapshot) -> bool {
        let current = (
            registry.workspaces.len(),
            registry
                .workspaces
                .iter()
                .map(|workspace| workspace.windows.len())
                .sum(),
            registry.panes.len(),
        );
        let ended = match self.previous {
            Some(previous) => {
                (previous.0 > 0 && current.0 == 0)
                    || (previous.1 > 0 && current.1 == 0)
                    || (previous.2 > 0 && current.2 == 0)
            }
            None => false,
        };
        self.previous = Some(current);
        ended
    }
}

struct EmptyMetadata {
    registry: Arc<RegistrySnapshot>,
    rows: Arc<[crate::controller::SidebarRow]>,
    snapshots: Arc<HashMap<String, PaneSnapshot>>,
    statuses: Arc<HashMap<String, &'static str>>,
    history: Arc<HashMap<String, (u64, u64)>>,
}
impl EmptyMetadata {
    fn new() -> Self {
        Self {
            registry: Arc::new(empty_registry()),
            rows: Arc::from([]),
            snapshots: Arc::new(HashMap::new()),
            statuses: Arc::new(HashMap::new()),
            history: Arc::new(HashMap::new()),
        }
    }
}

fn refresh_presentation(index: usize, session: &mut Session, empty: &EmptyMetadata) -> bool {
    if !session.present {
        return session.presentation.take().is_some();
    }
    let owner = crate::tree::Owner {
        slot: index,
        generation: session.generation,
    };
    let status = match session.phase {
        Phase::Queued => SessionStatus::Queued,
        Phase::Connecting if session.ever_active => SessionStatus::Reconnecting,
        Phase::Connecting => SessionStatus::Connecting,
        Phase::Activating => SessionStatus::Activating,
        Phase::Online => SessionStatus::Online,
        Phase::Offline => SessionStatus::Offline,
        Phase::Rejected => SessionStatus::Rejected,
    };
    let previous = session
        .presentation
        .as_ref()
        .filter(|previous| previous.owner == owner);
    let (registry, rows, snapshots, statuses, history, workspace, window, focused) =
        if let Some(app) = session.app.as_mut() {
            let unchanged_registry = previous.filter(|previous| {
                previous.group.status == SessionStatus::Online
                    && previous.registry.revision == app.registry.revision
            });
            let registry = match unchanged_registry {
                Some(previous) => Arc::clone(&previous.registry),
                None => Arc::new(app.registry.clone()),
            };
            let state = &mut app.state;
            state.sidebar.reconcile(
                &app.registry,
                state.workspace.as_deref(),
                state.window.as_deref(),
                state.focused.as_deref(),
            );
            let rows = previous
                .filter(|previous| previous.rows.as_ref() == state.sidebar.rows.as_slice())
                .map(|previous| Arc::clone(&previous.rows))
                .unwrap_or_else(|| Arc::from(state.sidebar.rows.clone()));
            let old_snapshots = previous.map_or(&empty.snapshots, |previous| &previous.snapshots);
            let live_count = app
                .views
                .values()
                .filter(|view| view.live_metadata().is_some())
                .count();
            let snapshots_changed = old_snapshots.len() != live_count
                || app.views.iter().any(|(id, view)| {
                    view.live_metadata().is_some()
                        && old_snapshots.get(id).is_none_or(|snapshot| {
                            snapshot.snapshot_revision != view.metadata.snapshot_revision
                        })
                });
            let snapshots = if snapshots_changed {
                Arc::new(
                    app.views
                        .iter()
                        .filter_map(|(id, view)| {
                            view.live_metadata()
                                .map(|metadata| (id.clone(), metadata.clone()))
                        })
                        .collect(),
                )
            } else {
                Arc::clone(old_snapshots)
            };
            let old_statuses = previous.map_or(&empty.statuses, |previous| &previous.statuses);
            let statuses_changed = old_statuses.len()
                != app
                    .views
                    .keys()
                    .filter(|pane| app.badge(pane).is_some())
                    .count()
                || app
                    .views
                    .keys()
                    .any(|pane| app.badge(pane).as_ref() != old_statuses.get(pane));
            let statuses = if statuses_changed {
                Arc::new(
                    app.views
                        .keys()
                        .filter_map(|pane| app.badge(pane).map(|status| (pane.clone(), status)))
                        .collect(),
                )
            } else {
                Arc::clone(old_statuses)
            };
            let old_history = previous.map_or(&empty.history, |previous| &previous.history);
            let history_changed = old_history.len()
                != app
                    .views
                    .keys()
                    .filter(|pane| app.history(pane).is_some())
                    .count()
                || app
                    .views
                    .keys()
                    .any(|pane| app.history(pane).as_ref() != old_history.get(pane));
            let history = if history_changed {
                Arc::new(
                    app.views
                        .keys()
                        .filter_map(|pane| app.history(pane).map(|range| (pane.clone(), range)))
                        .collect(),
                )
            } else {
                Arc::clone(old_history)
            };
            (
                registry,
                rows,
                snapshots,
                statuses,
                history,
                app.state.workspace.as_ref(),
                app.state.window.as_ref(),
                app.state.focused.as_ref(),
            )
        } else {
            (
                Arc::clone(&empty.registry),
                Arc::clone(&empty.rows),
                Arc::clone(&empty.snapshots),
                Arc::clone(&empty.statuses),
                Arc::clone(&empty.history),
                None,
                None,
                None,
            )
        };
    let host = match &session.target {
        SessionTarget::Remote(target) => Some(target.destination.as_str()),
        SessionTarget::Local { .. } => None,
    };
    let name = match session.identity.as_ref() {
        Some(identity) => std::borrow::Cow::Borrowed(identity.name.as_str()),
        None => match &session.target {
            SessionTarget::Remote(target) => {
                std::borrow::Cow::Borrowed(target.session_name.as_str())
            }
            SessionTarget::Local {
                name: Some(name), ..
            } => std::borrow::Cow::Borrowed(name.as_str()),
            SessionTarget::Local { socket, .. } => socket
                .file_name()
                .unwrap_or(socket.as_os_str())
                .to_string_lossy(),
        },
    };
    let can_stop = session.phase == Phase::Online && session.stop == StopState::None;
    if previous.is_some_and(|previous| {
        previous.owner == owner
            && previous.can_stop == can_stop
            && previous.group.name == name.as_ref()
            && previous.group.host.as_deref() == host
            && previous.group.status == status
            && previous.group.detail == session.status
            && Arc::ptr_eq(&previous.registry, &registry)
            && Arc::ptr_eq(&previous.rows, &rows)
            && Arc::ptr_eq(&previous.snapshots, &snapshots)
            && Arc::ptr_eq(&previous.statuses, &statuses)
            && Arc::ptr_eq(&previous.history, &history)
            && previous.workspace.as_ref() == workspace
            && previous.window.as_ref() == window
            && previous.focused.as_ref() == focused
    }) {
        return false;
    }
    session.presentation = Some(Arc::new(crate::tree::Session {
        owner,
        can_stop,
        project_host: match &session.target {
            SessionTarget::Local { .. } => crate::project_colors::ProjectHost::Local,
            SessionTarget::Remote(target) => crate::project_colors::ProjectHost::Remote {
                destination: target.destination.clone(),
                ssh_config: target.ssh_config.clone(),
            },
        },
        group: SessionGroup {
            name: name.into_owned(),
            host: host.map(str::to_owned),
            status,
            detail: session.status.clone(),
        },
        registry,
        rows,
        snapshots,
        statuses,
        history,
        workspace: workspace.cloned(),
        window: window.cloned(),
        focused: focused.cloned(),
    }));
    true
}

fn empty_registry() -> RegistrySnapshot {
    RegistrySnapshot {
        graphical_panes: Vec::new(),
        chat_panes: Vec::new(),
        revision: 0,
        workspaces: Vec::new(),
        panes: Vec::new(),
    }
}

impl Coordinator {
    pub fn new(targets: Vec<SessionTarget>, options: Options, size: Size) -> Result<Self> {
        let mut exact = HashSet::new();
        let targets = targets
            .into_iter()
            .filter(|target| exact.insert(target.key()))
            .collect::<Vec<_>>();
        anyhow::ensure!(
            !targets.is_empty(),
            "at least one session target is required"
        );
        let jobs = jobs::Scope::new(8)?;
        let connections = jobs::Jobs::new(CONNECTION_WORKERS)?;
        let retirement_limit = targets
            .len()
            .saturating_mul(2)
            .saturating_add(CONNECTION_WORKERS);
        let retirement_jobs = jobs::Jobs::with_workers(retirement_limit, 2)?;
        let tree = Arc::new(Mutex::new(crate::tree::Tree::new()));
        let toasts = Arc::new(Mutex::new(toast::ToastStack::default()));
        let diagnostics = Arc::new(Mutex::new(diagnostics::Store::default()));
        let registry = empty_registry();
        let state = Controller::new(&registry);
        let socket = Endpoint::unavailable();
        let input = InputPump::new(&socket)?;
        let offline = App::new(
            socket,
            options.clone(),
            None,
            registry,
            size,
            AppRuntime {
                jobs: jobs.scope()?,
                input,
                state,
                tree: Arc::clone(&tree),
                toasts: Arc::clone(&toasts),
                diagnostics: Arc::clone(&diagnostics),
                harness_hints: Arc::new(Mutex::new(crate::harness_hint::Seen::default())),
            },
        );
        let sessions = targets
            .into_iter()
            .map(|target| Session::new(target, Instant::now()))
            .collect();
        Ok(Self {
            sessions,
            selected: 0,
            activate_on_admission: Some(0),
            offline,
            options,
            jobs,
            connections: Some(connections),
            spinner: Spinner::new(Instant::now(), SESSION_SPINNER_FRAMES),
            started: false,
            tree,
            toasts,
            diagnostics,
            tree_owner: None,
            release_owners: HashMap::new(),
            offer_origins: VecDeque::new(),
            presentation_dirty: true,
            empty: EmptyMetadata::new(),
            pointer_tombstone: false,
            admissions: HashMap::new(),
            retirements: HashSet::new(),
            retirement_jobs: Some(retirement_jobs),
            desktop: crate::desktop::Desktop::default(),
            notification_turn: 0,
            channel_activation: None,
            stops: HashMap::new(),
            stop_error: None,
            widgets: Support::Unknown,
        })
    }

    pub fn app(&self) -> &App {
        self.sessions[self.selected]
            .app
            .as_ref()
            .unwrap_or(&self.offline)
    }
    pub fn app_mut(&mut self) -> &mut App {
        self.sessions[self.selected]
            .app
            .as_mut()
            .unwrap_or(&mut self.offline)
    }
    pub fn namespace(&self) -> (u64, u64) {
        (
            self.selected as u64 + 1,
            self.sessions[self.selected].generation,
        )
    }

    pub fn current_owner(&self) -> crate::tree::Owner {
        crate::tree::Owner {
            slot: self.selected,
            generation: self.sessions[self.selected].generation,
        }
    }

    pub(super) fn composer_drop_app(&mut self, owner: crate::tree::Owner) -> Option<&mut App> {
        let session = self.sessions.get_mut(owner.slot)?;
        (session.generation == owner.generation).then_some(())?;
        session.app.as_mut()
    }

    pub fn should_exit(&self) -> bool {
        !self.sessions.iter().any(|session| session.present) && self.stops.is_empty()
    }

    fn publish(
        &mut self,
        attachment: usize,
        generation: u64,
        run: impl FnOnce() -> Result<Admission> + Send + 'static,
    ) -> Result<()> {
        self.connections
            .as_mut()
            .context("connection executor is shut down")?
            .submit(format!("{attachment}:{generation}"), run)
    }

    fn start(&mut self, index: usize, size: Size) -> Result<()> {
        let session = &mut self.sessions[index];
        session.generation = session
            .generation
            .checked_add(1)
            .context("session attempt generation exhausted")?;
        session.cancellation = CancellationToken::new();
        let cancellation = session.cancellation.clone();
        let generation = session.generation;
        session.next_attempt = None;
        session.phase = Phase::Connecting;
        session.status.clear();
        let connect: Box<dyn FnOnce() -> Result<Validated> + Send> = match &mut session.target {
            SessionTarget::Local {
                name,
                socket,
                spawn_defaults,
                prepare,
            } => {
                let name = name.clone();
                let socket = socket.clone();
                let defaults = spawn_defaults.clone();
                // Taking this before dispatch is intentional: even an ambiguous
                // bootstrap is never repeated by automatic or forced reconnect.
                let prepare = prepare.take();
                Box::new(move || {
                    anyhow::ensure!(!cancellation.is_cancelled(), "session connection cancelled");
                    if let Some(prepare) = prepare {
                        prepare(size, cancellation.clone())?;
                    }
                    anyhow::ensure!(!cancellation.is_cancelled(), "session connection cancelled");
                    let client = RegisteredClient::register_cancellable(&socket, &cancellation)?;
                    if let Some(name) = name {
                        anyhow::ensure!(
                            client.info().name == name,
                            "local target resolved to a different named session"
                        );
                    }
                    let owner = Attachment::Local(client);
                    anyhow::ensure!(!cancellation.is_cancelled(), "session connection cancelled");
                    Ok(Validated { owner, defaults })
                })
            }
            SessionTarget::Remote(target) => {
                let target = target.clone();
                // Consume before dispatch; losing the reply does not authorize
                // another session-open, even if registration never succeeded.
                let open_session = std::mem::take(&mut session.remote_bootstrap_pending)
                    .then(|| size.bounded_for_pane());
                Box::new(move || {
                    let (session, defaults) = crate::remote::RemoteSession::register_cancellable(
                        target,
                        open_session,
                        cancellation.clone(),
                    )?;
                    let mut owner = Attachment::Remote(session);
                    if cancellation.is_cancelled() {
                        return Err(cancel_admission(
                            &mut owner,
                            anyhow::anyhow!("session connection cancelled"),
                        ));
                    }
                    Ok(Validated { owner, defaults })
                })
            }
        };
        let remote = matches!(&self.sessions[index].target, SessionTarget::Remote(_));
        self.publish(index, generation, move || {
            connect().map(Box::new).map(Admission::Validated)
        })?;
        self.admissions.insert((index, generation), remote);
        Ok(())
    }

    fn activate(&mut self, index: usize, mut validated: Validated) -> Result<()> {
        let info = validated.owner.info().clone();
        if let Err(error) = validate_identity(
            self.sessions[index].expected_session.as_deref(),
            &info,
            self.sessions
                .iter()
                .enumerate()
                .filter(|(other, session)| *other != index && session.present)
                .filter_map(|(_, session)| session.identity.as_ref()),
        ) {
            self.enqueue_retirement(
                index,
                self.sessions[index].generation,
                validated.owner,
                None,
                None,
                true,
            )?;
            return Err(error);
        }
        let session = &mut self.sessions[index];
        session
            .expected_session
            .get_or_insert_with(|| info.session_id.clone());
        session.identity = Some(info);
        session.phase = Phase::Activating;
        session.status.clear();
        let generation = session.generation;
        let cancellation = session.cancellation.clone();
        let detach_others = session.initial_activation
            && (self.options.detach_others
                || matches!(&session.target, SessionTarget::Remote(target) if target.detach_others));
        // This policy is consumed at dispatch, including an ambiguous response.
        session.initial_activation = false;
        let remote = matches!(&validated.owner, Attachment::Remote(_));
        self.publish(index, generation, move || {
            let initialized =
                (|| -> Result<(RegistrySnapshot, Pump<RegistryUpdate>, InputPump)> {
                    validated.owner.activate(detach_others, &cancellation)?;
                    anyhow::ensure!(!cancellation.is_cancelled(), "session activation cancelled");
                    let endpoint = validated.owner.endpoint();
                    let registry: RegistryResult = serde_json::from_value(
                        endpoint.checked_cancellable(Operation::Inspect, &cancellation)?,
                    )?;
                    let input = InputPump::new(&endpoint)?;
                    let registry_pump = updates::registry(&endpoint, registry.registry.revision)?;
                    Ok((registry.registry, registry_pump, input))
                })();
            match initialized {
                Ok((registry, registry_pump, input)) => Ok(Admission::Active(Box::new(Active {
                    validated,
                    registry,
                    registry_pump,
                    input,
                }))),
                Err(error) => Err(cancel_admission(&mut validated.owner, error)),
            }
        })?;
        self.admissions.insert((index, generation), remote);
        Ok(())
    }

    /// Connection failure retains the named target. Only an actually admitted
    /// owner is eligible for automatic reconnect; initial errors require R.
    fn fail(&mut self, index: usize, error: anyhow::Error) -> Result<()> {
        if self.sessions[index].stop == StopState::Pending {
            return Ok(());
        }
        self.retire_current(index, false)?;
        let session = &mut self.sessions[index];
        let outcome = session.record_failure(&error, Instant::now());
        let summary = format!("Session connection failed: {}", session.target.label());
        let details = diagnostics::technical(format_args!("{error:#}"));
        session.diagnostic = Some(
            self.diagnostics
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .record(&summary, &details, outcome),
        );
        Ok(())
    }

    /// Native semantic closure is different from an unavailable transport.
    /// Stable slots remain for already-admitted releases and cleanup receipts.
    fn remove(&mut self, index: usize, size: Size, graceful: bool) -> Result<()> {
        self.retire_current(index, graceful)?;
        let session = &mut self.sessions[index];
        session.present = false;
        session.identity = None;
        session.reconnect_window = None;
        session.next_attempt = None;
        session.presentation = None;
        self.presentation_dirty = true;
        if index == self.selected
            && let Some(next) = self.sessions.iter().position(|session| session.present)
        {
            self.select(next, size)?;
        }
        Ok(())
    }

    fn retire_current(&mut self, index: usize, graceful: bool) -> Result<()> {
        self.remember_origins();
        if self
            .channel_activation
            .as_ref()
            .is_some_and(|pending| pending.owner.slot == index || pending.origin.slot == index)
        {
            self.channel_activation = None;
        }
        let session = &mut self.sessions[index];
        if let Some(app) = &mut session.app {
            app.chat.widgets().retire_all();
        }
        let mut owner = session.owner.take();
        let retirement_token = if graceful && owner.is_some() {
            if let Some(owner) = &mut owner {
                owner.close_for_shutdown();
            }
            Some(std::mem::replace(
                &mut session.cancellation,
                CancellationToken::new(),
            ))
        } else {
            session.cancellation.cancel();
            if let Some(owner) = &mut owner {
                owner.cancel();
            }
            None
        };
        session.registry.take();
        session.notifications.take();
        session.catalog.take();
        session.usage.take();
        self.desktop.cancel_channels(crate::tree::Owner {
            slot: index,
            generation: session.generation,
        });
        self.tree
            .lock()
            .unwrap()
            .clear_chat_lines(crate::tree::Owner {
                slot: index,
                generation: session.generation,
            });
        session.notifications_attempted = false;
        let mut app = session.app.take();
        if let Some(app) = &mut app {
            if matches!(session.target, SessionTarget::Remote(_)) {
                session.reconnect_window = app.state.displayed_window();
            }
            app.chat.cancel_file_action();
            app.backgrounded = true;
            app.withdraw_all_harness_hints();
            app.cancel_composer_paste(None);
        }
        if let Some(app) = &mut app
            && index == self.selected
        {
            self.pointer_tombstone |= app.pointer_capture.is_some();
            transfer_terminal(app, &mut self.offline);
        }
        let generation = session.generation;
        if let Some(owner) = owner {
            self.enqueue_retirement(index, generation, owner, app, retirement_token, !graceful)?;
        }
        Ok(())
    }

    fn enqueue_retirement(
        &mut self,
        index: usize,
        generation: u64,
        mut owner: Attachment,
        app: Option<App>,
        token: Option<CancellationToken>,
        force: bool,
    ) -> Result<()> {
        if force {
            owner.cancel();
        }
        self.track_retirement(index, generation, move || {
            let _token = token;
            match app {
                Some(app) => finish_app(app, &mut owner),
                None => owner.detach(),
            }
        })
    }

    fn retire_admission(
        &mut self,
        index: usize,
        generation: u64,
        mut admission: Admission,
    ) -> Result<()> {
        match &mut admission {
            Admission::Validated(validated) => validated.owner.cancel(),
            Admission::Active(active) => active.validated.owner.cancel(),
        }
        // Keep the complete accepted resource bundle off the UI path: even an
        // otherwise unused InputPump may still have worker teardown to settle.
        self.track_retirement(index, generation, move || match admission {
            Admission::Validated(mut validated) => validated.owner.detach(),
            Admission::Active(active) => {
                let Active {
                    mut validated,
                    mut registry_pump,
                    input,
                    ..
                } = *active;
                registry_pump.cancel();
                drop(input);
                validated.owner.detach()
            }
        })
    }

    fn complete_retirement(&mut self, completion: jobs::Completion<Retirement>) -> Result<()> {
        let (index, generation) = completion
            .key
            .split_once(':')
            .context("invalid retirement key")?;
        let (index, generation) = (index.parse::<usize>()?, generation.parse::<u64>()?);
        anyhow::ensure!(
            self.retirements.remove(&(index, generation)),
            "unknown retirement completion"
        );
        self.sessions[index].retiring = self.sessions[index]
            .retiring
            .checked_sub(1)
            .context("retirement count underflow")?;
        let retired = completion.result.with_context(|| {
            format!(
                "{}: attachment generation {generation} retirement",
                self.sessions[index].target.label()
            )
        })?;
        if let Some(error) = retired.error {
            bail!(
                "{}: attachment generation {generation} cleanup failed: {error}",
                self.sessions[index].target.label()
            );
        }
        Ok(())
    }

    fn track_retirement(
        &mut self,
        index: usize,
        generation: u64,
        retire: impl FnOnce() -> Result<()> + Send + 'static,
    ) -> Result<()> {
        self.retirement_jobs
            .as_mut()
            .context("retirement executor is shut down")?
            .submit(format!("{index}:{generation}"), move || {
                Ok(Retirement {
                    error: retire().err().map(|error| format!("{error:#}")),
                })
            })?;
        self.retirements.insert((index, generation));
        self.sessions[index].retiring += 1;
        Ok(())
    }

    fn refresh_tree(&mut self) {
        let mut changed = std::mem::take(&mut self.presentation_dirty);
        for (index, session) in self.sessions.iter_mut().enumerate() {
            changed |= refresh_presentation(index, session, &self.empty);
        }
        let owner = self.current_owner();
        if changed || self.tree_owner != Some(owner) {
            let sessions = self
                .sessions
                .iter()
                .filter_map(|session| session.presentation.as_ref().cloned())
                .collect();
            self.tree
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .reconcile(sessions, owner);
            self.tree_owner = Some(owner);
        }
        for (slot, session) in self.sessions.iter_mut().enumerate() {
            let owner = crate::tree::Owner {
                slot,
                generation: session.generation,
            };
            if let Some(lines) = session.app.as_mut().and_then(|app| app.chat.take_lines()) {
                self.tree.lock().unwrap().set_chat_lines(owner, lines);
            }
        }
    }

    fn confirm_stop(&mut self, owner: crate::tree::Owner) -> Result<()> {
        anyhow::ensure!(
            !self.options.read_only,
            "read-only client cannot stop a session"
        );
        let session = self
            .sessions
            .get(owner.slot)
            .context("session is no longer attached")?;
        anyhow::ensure!(
            session.present
                && session.generation == owner.generation
                && session.phase == Phase::Online
                && session.stop == StopState::None,
            "session is no longer available for a stop"
        );
        let identity = session
            .owner
            .as_ref()
            .context("session has no registered owner")?
            .info()
            .clone();
        let host = match &session.target {
            SessionTarget::Remote(target) => Some(target.destination.clone()),
            SessionTarget::Local { .. } => None,
        };
        self.app_mut().open_form(
            FormKind::StopSession(crate::controller::SessionStopTarget {
                owner,
                session: identity,
                host,
            }),
            String::new(),
        )
    }

    fn submit_stop(&mut self, target: crate::controller::SessionStopTarget) -> Result<()> {
        anyhow::ensure!(
            !self.options.read_only,
            "read-only client cannot stop a session"
        );
        let session = self
            .sessions
            .get(target.owner.slot)
            .context("session is no longer attached")?;
        anyhow::ensure!(
            session.present
                && session.generation == target.owner.generation
                && session.phase == Phase::Online
                && session.stop == StopState::None
                && session.identity.as_ref() == Some(&target.session),
            "session changed or a stop was already attempted; reopen confirmation"
        );
        let endpoint = session
            .owner
            .as_ref()
            .context("session has no registered owner")?
            .endpoint();
        endpoint.ensure_live()?;
        let key = target.key();
        let identity = target.session.clone();
        self.jobs.submit(key.clone(), move || {
            Ok(Background::SessionStop(endpoint.stop_session(&identity)))
        })?;
        let origin = self.current_owner();
        self.sessions[target.owner.slot].stop = StopState::Pending;
        if let Some(app) = &mut self.sessions[target.owner.slot].app {
            app.cancel_composer_paste(None);
        }
        self.sessions[target.owner.slot].next_attempt = None;
        self.stops.insert(key, PendingStop { target, origin });
        self.presentation_dirty = true;
        Ok(())
    }

    fn complete_stop(
        &mut self,
        completion: jobs::Completion<Background>,
        size: Size,
    ) -> Result<()> {
        let Some(pending) = self.stops.remove(&completion.key) else {
            bail!("session stop receipt lost its original intent");
        };
        let result = match completion.result {
            Ok(Background::SessionStop(result)) => result,
            Ok(_) => Err(anyhow::anyhow!(
                "session stop returned an unrelated receipt"
            )),
            Err(error) => Err(transport::mark_outcome_unknown(error)),
        };
        let owner = pending.target.owner;
        let current = self.sessions.get(owner.slot).is_some_and(|session| {
            session.generation == owner.generation
                && session.identity.as_ref() == Some(&pending.target.session)
        });
        if current {
            self.sessions[owner.slot].stop = StopState::Finished;
        }
        if let Some(app) = self
            .sessions
            .get_mut(pending.origin.slot)
            .filter(|session| session.generation == pending.origin.generation)
            .and_then(|session| session.app.as_mut())
            && let Some(form) = &mut app.state.form
            && matches!(&form.kind, FormKind::StopSession(target) if target == &pending.target)
            && form.pending.as_deref() == Some(completion.key.as_str())
        {
            form.pending = None;
            match &result {
                Ok(()) => app.cancel_modal(),
                Err(error) => {
                    form.ambiguous = transport::outcome_unknown(error);
                    form.error = Some(if form.ambiguous {
                        "Stop result unknown; it will not be repeated. Esc closes this dialog."
                            .into()
                    } else {
                        "Session stop failed. Esc closes this dialog; diagnostics retain details."
                            .into()
                    });
                }
            }
        }
        match result {
            Ok(()) => {
                if current && self.sessions[owner.slot].present {
                    self.remove(owner.slot, size, true)?;
                }
                self.app_mut().notify(format!(
                    "Session {} stopped; recovery retained",
                    pending.target.session.name
                ));
            }
            Err(error) => {
                self.app().report_failure(
                    &format!(
                        "Couldn't confirm stopping session {}.",
                        pending.target.session.name
                    ),
                    &error,
                );
                if current
                    && self.sessions[owner.slot].present
                    && self.sessions[owner.slot]
                        .app
                        .as_ref()
                        .is_some_and(|app| app.socket.is_revoked())
                {
                    self.fail(
                        owner.slot,
                        anyhow::anyhow!(
                            "session stop failed; inspect diagnostics before reconnecting"
                        ),
                    )?;
                }
                if !self.sessions.iter().any(|session| session.present) {
                    self.stop_error = Some(error);
                }
            }
        }
        self.presentation_dirty = true;
        Ok(())
    }

    fn dispatch_tree(
        &mut self,
        target: crate::tree::Target,
        action: crate::keyguide::Action,
        size: Size,
        preserve_hover: bool,
    ) -> Result<()> {
        use crate::{keyguide::Action, tree::Node};
        let index = target.owner.slot;
        if action == Action::OpenChat {
            self.app_mut().chat.set_channel_chooser(false);
        }
        if self
            .sessions
            .get(index)
            .is_none_or(|session| !session.present || session.generation != target.owner.generation)
            || !self.app().session_navigation_allowed()
        {
            return Ok(());
        }
        if action == Action::StopSession && target.node == Node::Session {
            if let Err(error) = self.confirm_stop(target.owner) {
                self.app_mut().notify(format!("{error:#}"));
            }
            return Ok(());
        }
        if action == Action::ReconnectSession {
            if target.node == Node::Session {
                if self.sessions[index].stop == StopState::Pending {
                    self.app_mut().notify(
                        "Session stop is still pending; reconnect was not attempted".into(),
                    );
                    return Ok(());
                }
                self.retire_current(index, false)?;
                self.sessions[index].queue_reconnect(Instant::now())?;
            }
            return Ok(());
        }
        if target.node == Node::Session && action == Action::ActivateSelected {
            self.select(index, size)?;
            if self.selected == index {
                self.activate_selected_session();
                self.app_mut().finish_sidebar(preserve_hover);
            }
            return Ok(());
        }
        if self.sessions[index].app.is_none() {
            return Ok(());
        }
        let changed_session = self.selected != index;
        self.select(index, size)?;
        if self.selected != index {
            return Ok(());
        }
        if changed_session {
            self.activate_selected_session();
        }
        let app = self.app_mut();
        app.synchronize_tree_focus();
        let native = match &target.node {
            Node::Native(native) => Some(native),
            Node::Session => None,
        };
        if let Err(error) = app.dispatch_tree_action(native, action, size, preserve_hover) {
            if transport::server_closing(&error) || app.socket.session_ended() {
                self.remove(index, size, true)?;
            } else {
                app.notify(format!("{error:#}"));
            }
        }
        Ok(())
    }

    /// Offer widgets in every attached session once this terminal confirmed graphics, also
    /// those in the background: their agents can post widgets for a user who looks at
    /// another. Only the shown session has the terminal's answers.
    fn offer_widgets(&mut self, probe: impl FnOnce() -> Support + Send + 'static) {
        let graphics = &self.app().colors.graphics;
        if !graphics.resolved() {
            return;
        }
        let graphics = graphics.supported();
        if graphics
            && self.widgets == Support::Unknown
            && !self.jobs.is_full()
            && !self.jobs.contains(PROBE)
        {
            // Later passes try again if it can't start now.
            let _ = self.jobs.submit(PROBE.into(), move || {
                Ok(Background::WidgetPrograms(probe()))
            });
        }
        for session in &mut self.sessions {
            if session.stop != StopState::Pending
                && let Some(app) = &mut session.app
            {
                app.offer_widgets(graphics, &self.widgets);
            }
        }
    }

    fn activate_selected_session(&mut self) {
        if let Some(app) = self.sessions[self.selected].app.as_mut() {
            app.activate_layout();
        } else {
            self.activate_on_admission = Some(self.selected);
        }
    }

    fn select(&mut self, index: usize, size: Size) -> Result<()> {
        if index == self.selected || index >= self.sessions.len() || !self.sessions[index].present {
            return Ok(());
        }
        if self.sessions[self.selected].present && !self.app().session_navigation_allowed() {
            return Ok(());
        }
        self.channel_activation = None;
        let old = self.selected;
        self.remember_origins();
        if let Some(app) = self.sessions[old].app.as_mut() {
            app.withdraw_pending_harness_hints();
            app.backgrounded = true;
            app.chat.hide_previews();
            app.popover.hide();
            app.role_activity(Some(false), false);
            let host_focused = app.host_focused;
            app.host_focused = false;
            app.retire_resize();
            app.selection_focus_lost();
            app.close_search();
            app.state.clear_zoom();
            let retired = app.sync_views(size, &[], &[], false);
            app.scope_input_result(retired)?;
            transfer_terminal(app, &mut self.offline);
            self.offline.host_focused = host_focused;
        }
        self.selected = index;
        self.activate_on_admission = None;
        if let Some(app) = self.sessions[index].app.as_mut() {
            transfer_terminal(&mut self.offline, app);
            app.backgrounded = false;
            app.present_harness_hints(true);
        }
        Ok(())
    }

    fn remember_origins(&mut self) {
        let index = self.selected;
        let generation = self.sessions[index].generation;
        if let Some(app) = self.sessions[index].app.as_ref() {
            for key in app.held.keys() {
                self.release_owners.insert(key.clone(), (index, generation));
            }
        }
    }

    pub fn tick(&mut self, size: Size) -> Result<()> {
        self.remember_origins();
        match self.app_mut().session_action.take() {
            Some(SessionAction::Tree {
                target,
                action,
                size,
                preserve_hover,
            }) => self.dispatch_tree(target, action, size, preserve_hover)?,
            Some(SessionAction::CiRefresh { owner, target }) => {
                let endpoint = self
                    .sessions
                    .get(owner.slot)
                    .filter(|session| session.present && session.generation == owner.generation)
                    .and_then(|session| session.app.as_ref())
                    .and_then(|app| app.ci_refresh_endpoint(&target));
                if let Some(endpoint) = endpoint {
                    if let Err(error) =
                        self.app_mut()
                            .queue_ci_refresh(owner, target.clone(), endpoint)
                    {
                        self.app_mut().popover.refresh_receipt(owner, &target, true);
                        self.app_mut().notify(format!("{error:#}"));
                    }
                } else {
                    self.app_mut().popover.refresh_receipt(owner, &target, true);
                }
            }
            Some(SessionAction::Stop(target)) => {
                let owner = target.owner;
                if let Err(error) = self.submit_stop(target) {
                    self.app()
                        .report_failure("Couldn't submit the session stop.", &error);
                    if let Some(form) = &mut self.app_mut().state.form
                        && matches!(&form.kind, FormKind::StopSession(captured) if captured.owner == owner)
                    {
                        form.pending = None;
                        form.error = Some(
                            "Session changed or stop was rejected. Esc closes this dialog.".into(),
                        );
                    }
                }
            }
            None => {}
        }
        for completion in self.jobs.latest()? {
            if completion.key == PROBE {
                self.widgets = match completion.result {
                    Ok(Background::WidgetPrograms(support)) => support,
                    _ => Support::Missing,
                };
                continue;
            }
            self.complete_stop(completion, size)?;
        }
        for completion in self.retirement_jobs.as_mut().unwrap().latest()? {
            if let Err(error) = self.complete_retirement(completion) {
                self.app_mut().notify(format!("{error:#}"));
            }
        }
        for completion in self.connections.as_mut().unwrap().latest()? {
            let completion = Completion::from_job(completion)?;
            let index = completion.attachment;
            self.admissions.remove(&(index, completion.generation));
            if !self.sessions[index].present
                || self.sessions[index].generation != completion.generation
            {
                if let Ok(admission) = completion.result {
                    self.retire_admission(index, completion.generation, admission)?;
                }
                continue;
            }
            // Cancellation of owned transport cleanup must never erase an
            // accepted current-generation failure. Successful cancelled owners
            // are retired, never activated.
            let result = if self.sessions[index].cancellation.is_cancelled() {
                match completion.result {
                    Ok(admission) => {
                        self.retire_admission(index, completion.generation, admission)?;
                        Err(anyhow::anyhow!(
                            "connection cancelled before admission completed"
                        ))
                    }
                    Err(error) => Err(error),
                }
            } else {
                completion.result
            };
            match result {
                Ok(Admission::Validated(validated)) => {
                    if let Err(error) = self.activate(index, *validated) {
                        if error.downcast_ref::<IdentityRejection>()
                            == Some(&IdentityRejection::Alias)
                        {
                            self.remove(index, size, false)?;
                        } else {
                            self.fail(index, error)?;
                        }
                    }
                }
                Ok(Admission::Active(active)) => {
                    let Active {
                        validated,
                        mut registry,
                        registry_pump,
                        input,
                    } = *active;
                    if self.options.read_only {
                        crate::local_chat::project(&mut registry);
                    }
                    let Validated { owner, defaults } = validated;
                    let initialized = self
                        .jobs
                        .scope_for(matches!(&owner, Attachment::Remote(_)))
                        .map(|jobs| {
                            let state = self.sessions[index].initial_controller(&registry);
                            App::new(
                                owner.endpoint(),
                                self.options.clone(),
                                Some(defaults),
                                registry,
                                size,
                                AppRuntime {
                                    jobs,
                                    input,
                                    state,
                                    tree: Arc::clone(&self.tree),
                                    toasts: Arc::clone(&self.toasts),
                                    diagnostics: Arc::clone(&self.diagnostics),
                                    harness_hints: Arc::clone(&self.sessions[index].harness_hints),
                                },
                            )
                        });
                    let mut app = match initialized {
                        Ok(app) => app,
                        Err(error) => {
                            self.enqueue_retirement(
                                index,
                                completion.generation,
                                owner,
                                None,
                                None,
                                true,
                            )?;
                            self.fail(index, error.context("client setup failed"))?;
                            continue;
                        }
                    };
                    app.namespace = (index as u64 + 1, completion.generation);
                    app.display_runtime = Some(owner.info().session_instance_id.clone());
                    app.state.remote = self.sessions[index].target.provenance();
                    app.notification_source = Some(self.sessions[index].target.label());
                    if index == self.selected {
                        transfer_terminal(&mut self.offline, &mut app);
                        if self.activate_on_admission.take() == Some(index) {
                            app.activate_layout();
                        }
                    } else {
                        app.host_focused = false;
                        app.role_activity(Some(false), false);
                    }
                    app.backgrounded = index != self.selected;
                    let session = &mut self.sessions[index];
                    session.owner = Some(owner);
                    session.registry = Some(registry_pump);
                    match crate::catalog_updates::start(app.socket.clone()) {
                        Ok(catalog) => session.catalog = Some(catalog),
                        Err(error) => app.chat.catalog_error(&error),
                    }
                    match crate::usage_updates::start(app.socket.clone()) {
                        Ok(observer) => session.usage = Some(observer),
                        Err(error) => app.usage.unavailable(&format!("{error:#}")),
                    }
                    if index == self.selected {
                        app.present_harness_hints(true);
                    }
                    session.app = Some(app);
                    session.failures = 0;
                    session.ever_active = true;
                    session.diagnostic = None;
                    session.membership = Membership::default();
                    session.phase = Phase::Online;
                    session.status = "online".into();
                }
                Err(error)
                    if error.is::<transport::client_lifetime::NativeRetirement>()
                        || transport::server_closing(&error) =>
                {
                    self.remove(index, size, true)?;
                }
                Err(error) => self.fail(index, error)?,
            }
        }
        for index in 0..self.sessions.len() {
            let stopping = self.sessions[index].stop == StopState::Pending;
            let lifecycle = self.sessions[index]
                .owner
                .as_mut()
                .map(|owner| owner.lifecycle_for_stop(stopping));
            match lifecycle {
                Some(Ok(Lifecycle::Detached { reason: _ })) => {
                    self.remove(index, size, true)?;
                    continue;
                }
                Some(Ok(Lifecycle::TransportClosed)) => {
                    self.fail(index, anyhow::anyhow!("transport closed"))?;
                    continue;
                }
                Some(Err(error)) => {
                    self.fail(index, error)?;
                    continue;
                }
                _ => {}
            }
            if self.sessions[index].stop == StopState::Pending {
                continue;
            }
            let session = &mut self.sessions[index];
            if let Some(app) = &mut session.app {
                if let Some(owner) = &mut session.owner {
                    let events = owner.take_role_events();
                    if events.roster {
                        app.chat.invalidate_roster();
                    }
                    if let Some(revision) = events.approvals {
                        app.roles.invalidate(revision);
                    }
                }
                let maintained = (|| -> Result<()> {
                    for failure in app.input.check()? {
                        app.record_input_failure(failure);
                    }
                    app.reap_retiring()?;
                    app.reap_responses();
                    app.poll_path_completion();
                    let pointer = app.flush_pointer_releases();
                    app.scope_input_result(pointer)?;
                    let selection = app.flush_selection_release();
                    app.scope_input_result(selection)?;
                    app.complete_background()?;
                    app.schedule_roles();
                    app.expire_devices()?;
                    let keys = app.flush_key_releases();
                    app.scope_input_result(keys)?;
                    if let Some(update) = session.registry.as_mut().unwrap().latest()?
                        && update.registry.revision >= app.registry.revision
                    {
                        app.apply_registry_update(update, index == self.selected);
                    }
                    if index != self.selected {
                        // Complete late attaches directly into retirement, never
                        // poll their frames or acquire hidden size/device leases.
                        let retired = app.sync_views(size, &[], &[], false);
                        app.scope_input_result(retired)?;
                    }
                    Ok(())
                })();
                if let Err(error) = maintained {
                    if transport::server_closing(&error) || app.socket.session_ended() {
                        self.remove(index, size, true)?;
                    } else {
                        self.fail(index, error)?;
                    }
                } else if session.membership.observe(&app.registry) {
                    self.remove(index, size, true)?;
                }
            }
            if let Some(update) = self.sessions[index]
                .catalog
                .as_mut()
                .and_then(|catalog| catalog.next())
            {
                self.apply_channel_catalog(index, update);
            }
            if let Some(update) = self.sessions[index]
                .usage
                .as_mut()
                .and_then(|usage| usage.next())
            {
                let session = &mut self.sessions[index];
                if let Some(app) = &mut session.app {
                    match update {
                        Ok(snapshot) => app.accept_usage(snapshot),
                        Err(error) => {
                            session.usage.take();
                            app.usage.unavailable(&format!("{error:#}"));
                        }
                    }
                }
            }
        }
        self.offer_widgets(super::inline_widget::probe);
        self.complete_channel_activation(size)?;
        if self.started {
            for remote in [false, true] {
                for index in 0..self.sessions.len() {
                    if !self.sessions[index].present
                        || matches!(&self.sessions[index].target, SessionTarget::Remote(_))
                            != remote
                        || self.sessions[index].retiring >= 2
                        || self.sessions[index]
                            .next_attempt
                            .is_none_or(|deadline| Instant::now() < deadline)
                    {
                        continue;
                    }
                    let remote_running = self.admissions.values().filter(|remote| **remote).count();
                    if !admission_available(self.admissions.len(), remote_running, remote) {
                        break;
                    }
                    if let Err(error) = self.start(index, size) {
                        self.fail(index, error)?;
                    }
                }
            }
        } else {
            self.started = true;
        }
        self.refresh_tree();
        let now = Instant::now();
        let busy_visible = {
            let tree = self.tree.lock().unwrap_or_else(|error| error.into_inner());
            tree.rows
                .iter()
                .skip(tree.scroll)
                .take(tree.viewport_rows())
                .any(|row| {
                    row.kind == crate::tree::Kind::Session
                        && tree
                            .session(row.owner)
                            .is_some_and(|session| session.group.status.busy())
                })
        };
        self.spinner.set_active(busy_visible, now);
        self.spinner.advance(now);
        let spinner = self.spinner.glyph();
        let namespace = self.namespace();
        self.offline.namespace = namespace;
        self.offline.session_diagnostic = self.sessions[self.selected].diagnostic;
        let app = self.app_mut();
        app.synchronize_tree_focus();
        app.state.session_spinner = spinner;
        Ok(())
    }

    fn apply_channel_catalog(
        &mut self,
        index: usize,
        update: Result<crate::catalog_updates::Update>,
    ) {
        use crate::catalog_updates::Update;
        let session = &mut self.sessions[index];
        let Some(app) = &mut session.app else { return };
        match update {
            Ok(Update::Snapshot(catalog)) => app.chat.replace_catalog(catalog),
            Ok(Update::Reset) => app.chat.reset_catalog(),
            Ok(Update::Changes(changes)) => app.chat.apply_catalog_changes(changes),
            Err(error) => {
                session.catalog.take();
                app.chat.catalog_error(&error);
            }
        }
    }

    pub fn append_poll_fds(&self, fds: &mut Vec<libc::pollfd>) {
        fds.push(libc::pollfd {
            fd: self.connections.as_ref().unwrap().wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        fds.push(libc::pollfd {
            fd: self.retirement_jobs.as_ref().unwrap().wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        fds.push(libc::pollfd {
            fd: self.jobs.wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        if let Some(pending) = &self.channel_activation {
            fds.push(libc::pollfd {
                fd: pending.lookup.wake.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        for (index, session) in self.sessions.iter().enumerate() {
            if session.stop == StopState::Pending {
                if let Some(owner) = &session.owner {
                    fds.push(libc::pollfd {
                        fd: owner.lifetime_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    });
                }
                continue;
            }
            for fd in [
                session.owner.as_ref().map(Attachment::lifetime_fd),
                session.registry.as_ref().map(|pump| pump.wake.as_raw_fd()),
                session
                    .catalog
                    .as_ref()
                    .map(|observer| observer.wake.as_raw_fd()),
                session
                    .notifications
                    .as_ref()
                    .map(|observer| observer.wake.as_raw_fd()),
                session
                    .usage
                    .as_ref()
                    .map(|observer| observer.wake.as_raw_fd()),
                session
                    .app
                    .as_ref()
                    .filter(|_| index != self.selected)
                    .map(|app| app.input.wake.as_raw_fd()),
                session
                    .app
                    .as_ref()
                    .and_then(|app| app.path_completion_fd()),
            ]
            .into_iter()
            .flatten()
            {
                fds.push(libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
    }
    pub fn timeout(&self, timeout: i32) -> i32 {
        let now = Instant::now();
        let active = self.admissions.len();
        let remote = self.admissions.values().filter(|remote| **remote).count();
        self.sessions
            .iter()
            .filter(|session| {
                session.present
                    && session.retiring < 2
                    && admission_available(
                        active,
                        remote,
                        matches!(&session.target, SessionTarget::Remote(_)),
                    )
            })
            .filter_map(|session| session.next_attempt)
            .chain(self.spinner.next_deadline())
            .chain(self.desktop.deadline())
            .chain(
                self.sessions
                    .iter()
                    .filter_map(|session| session.app.as_ref()?.role_retry_deadline()),
            )
            .chain(self.sessions.iter().filter_map(|session| {
                Some(session.app.as_ref()?.composer_paste.as_ref()?.deadline())
            }))
            .fold(timeout, |timeout, deadline| {
                timeout.min(
                    deadline
                        .saturating_duration_since(now)
                        .as_nanos()
                        .div_ceil(1_000_000)
                        .min(i32::MAX as u128) as i32,
                )
            })
    }

    pub(super) fn desktop_notifications(
        &mut self,
        terminal: &mut TerminalGuard,
        out: &mut impl Write,
    ) -> Result<()> {
        terminal.expire_notifications(Instant::now());
        let sessions = &self.sessions;
        self.desktop.expire(
            |owner| {
                sessions.get(owner.slot).is_some_and(|session| {
                    session.present
                        && session.generation == owner.generation
                        && session.owner.is_some()
                })
            },
            terminal,
            out,
        )?;
        self.channel_notifications(terminal, out)?;
        if !terminal
            .notification_capabilities()
            .is_some_and(|caps| caps.title)
        {
            return Ok(());
        }
        for index in 0..self.sessions.len() {
            let session = &mut self.sessions[index];
            if session.phase != Phase::Online || session.notifications_attempted {
                continue;
            }
            let Some(owner) = &session.owner else {
                continue;
            };
            session.notifications_attempted = true;
            match crate::notification_updates::start(owner.endpoint()) {
                Ok(observer) => session.notifications = Some(observer),
                Err(error) => self.app_mut().notify(format!(
                    "Desktop notification subscription unavailable: {error:#}"
                )),
            }
        }
        let count = self.sessions.len();
        for offset in 0..count {
            let index = (self.notification_turn + offset) % count;
            let Some(update) = self.sessions[index]
                .notifications
                .as_mut()
                .and_then(|observer| observer.next())
            else {
                continue;
            };
            self.notification_turn = (index + 1) % count;
            let page = match update {
                Ok(page) => page,
                Err(error) => {
                    self.sessions[index].notifications.take();
                    self.app_mut().notify(format!(
                        "Desktop notification subscription stopped: {error:#}"
                    ));
                    break;
                }
            };
            if page.gap {
                self.app_mut()
                    .notify("Some desktop notifications were missed".into());
            }
            if !page.health.healthy {
                self.app_mut().notify(format!(
                    "Notification history is unhealthy: {}",
                    page.health
                        .error
                        .as_deref()
                        .unwrap_or("unknown storage error")
                ));
            }
            let session = &self.sessions[index];
            let owner = crate::tree::Owner {
                slot: index,
                generation: session.generation,
            };
            let Some(attachment) = &session.owner else {
                continue;
            };
            let physically_focused =
                index == self.selected && terminal.observed_focus() == Some(true);
            let attended = physically_focused
                .then(|| session.app.as_ref().and_then(App::focused_application))
                .flatten();
            for record in page.notifications {
                if !crate::desktop::source_session_is_current(
                    record.source.session(),
                    attachment.info(),
                ) {
                    continue;
                }
                match &record.source {
                    NotificationSource::Pane(source) => {
                        let context = session
                            .app
                            .as_ref()
                            .map(|app| {
                                crate::desktop::Context::resolve(
                                    source,
                                    attachment.info(),
                                    &app.registry,
                                )
                            })
                            .unwrap_or_default();
                        if context.current
                            && attended
                                .as_ref()
                                .is_some_and(|(pane, _)| *pane == source.pane_id)
                        {
                            continue;
                        }
                        let context = context.description(source);
                        self.desktop.show(owner, record, &context, terminal, out)?;
                    }
                    NotificationSource::Channel(_) => {
                        self.desktop.queue_channel(owner, record);
                    }
                    NotificationSource::Session(_) => {
                        let context = safe_text(&attachment.info().name);
                        self.desktop.show(owner, record, &context, terminal, out)?;
                    }
                }
            }
            out.flush()?;
            break;
        }
        Ok(())
    }

    fn channel_notifications(
        &mut self,
        terminal: &mut TerminalGuard,
        out: &mut impl Write,
    ) -> Result<()> {
        let now = Instant::now();
        let mut attempted = false;
        for _ in 0..bkpr_protocol::channels::MAX_PAGE_LIMIT {
            let Some(alert) = self.desktop.next_channel(now) else {
                break;
            };
            let Some(session) = self.sessions.get(alert.owner.slot).filter(|session| {
                session.present
                    && session.phase == Phase::Online
                    && session.generation == alert.owner.generation
            }) else {
                continue;
            };
            let NotificationSource::Channel(source) = &alert.record.source else {
                continue;
            };
            let Some(attachment) = &session.owner else {
                continue;
            };
            if !crate::desktop::source_session_is_current(&source.session, attachment.info()) {
                continue;
            }
            let app = session.app.as_ref();
            let channel =
                app.and_then(|app| app.chat.channel(&source.workspace_id, &source.channel_id));
            let attending = alert.owner.slot == self.selected
                && terminal.observed_focus() == Some(true)
                && channel.is_some()
                && app.is_some_and(|app| {
                    app.chat.workspace() == Some(source.workspace_id.as_str())
                        && app.chat.is_attending()
                        && app.chat_active()
                        && !app.state.sidebar.active
                        && !app.state.prefix
                        && app.session_navigation_allowed()
                        && !app.diagnostic_active()
                        && app.image_viewer.is_none()
                        && app.chat.rendered(
                            &source.channel_id,
                            &source.message_id,
                            source.sequence,
                        )
                });
            if attending {
                continue;
            }
            let workspace = app.and_then(|app| {
                app.registry
                    .workspaces
                    .iter()
                    .find(|workspace| workspace.id == source.workspace_id)
            });
            let context = format!(
                "{} · {} · {}",
                safe_text(&attachment.info().name),
                safe_text(workspace.map_or("Unknown workspace", |workspace| &workspace.name)),
                safe_text(channel.map_or("Unknown channel", |channel| &channel.name)),
            );
            self.desktop
                .show(alert.owner, alert.record, &context, terminal, out)?;
            attempted = true;
        }
        if attempted {
            out.flush()?;
        }
        Ok(())
    }

    fn channel_notification_session(
        &self,
        owner: crate::tree::Owner,
        target: &ChannelNotificationSource,
    ) -> Option<(&Attachment, &App)> {
        let session = self.sessions.get(owner.slot)?;
        if !session.present
            || session.phase != Phase::Online
            || session.stop != StopState::None
            || session.generation != owner.generation
        {
            return None;
        }
        session
            .owner
            .as_ref()
            .zip(session.app.as_ref())
            .filter(|(attachment, app)| {
                !app.socket.is_revoked()
                    && crate::desktop::source_session_is_current(&target.session, attachment.info())
            })
    }

    fn channel_navigation_allowed(&self) -> bool {
        let app = self.app();
        app.session_navigation_allowed() && !app.diagnostic_active() && app.image_viewer.is_none()
    }

    fn start_channel_activation(
        &mut self,
        owner: crate::tree::Owner,
        target: ChannelNotificationSource,
    ) {
        let Some((attachment, app)) = self.channel_notification_session(owner, &target) else {
            self.app_mut()
                .notify("The original channel is no longer available.".into());
            return;
        };
        if !self.channel_navigation_allowed() {
            self.app_mut()
                .notify("Close the active dialog before opening the channel.".into());
            return;
        }
        let endpoint = attachment.endpoint();
        let workspace = app
            .chat
            .channel(&target.workspace_id, &target.channel_id)
            .is_none()
            .then(|| target.workspace_id.clone());
        let channel_id = target.channel_id.clone();
        let message_id = target.message_id.clone();
        let sequence = target.sequence;
        let lookup = crate::observation::Observer::spawn(
            "bkpr-channel-activation",
            endpoint,
            move |endpoint, mut publisher| async move {
                let result = async {
                    let summary = match workspace {
                        Some(workspace) => Some(
                            find_notification_channel(
                                &endpoint,
                                &publisher.cancellation,
                                workspace,
                                &channel_id,
                            )
                            .await?,
                        ),
                        None => None,
                    };
                    let payload = endpoint
                        .checked_observation_payload_async(
                            Operation::Channels {
                                request: ChannelRequest::Read {
                                    supports_attachment_spans: true,
                                    supports_events: true,
                                    supports_file_attachments: true,
                                    channel_id,
                                    message_id: message_id.clone(),
                                },
                            },
                            &publisher.cancellation,
                        )
                        .await?;
                    anyhow::ensure!(
                        matches!(payload, Payload::Channels(ChannelResponse::Message { message })
                            if message.message.id == message_id && message.message.sequence == sequence),
                        "channel notification does not match the retained message",
                    );
                    Ok(summary)
                }
                .await;
                publisher.send(&endpoint, result).await;
            },
        );
        match lookup {
            Ok(lookup) => {
                self.channel_activation = Some(ChannelActivation {
                    origin: self.current_owner(),
                    origin_selection: self.app().selection_epoch,
                    owner,
                    target,
                    lookup,
                });
            }
            Err(error) => {
                self.app()
                    .report_failure("Couldn't open the channel notification.", &error);
            }
        }
    }

    fn complete_channel_activation(&mut self, size: Size) -> Result<()> {
        let Some(pending) = self.channel_activation.as_ref() else {
            return Ok(());
        };
        if pending.origin != self.current_owner()
            || pending.origin_selection != self.app().selection_epoch
            || !self.channel_navigation_allowed()
            || self
                .channel_notification_session(pending.owner, &pending.target)
                .is_none()
        {
            self.channel_activation = None;
            return Ok(());
        }
        let Some(result) = self.channel_activation.as_mut().unwrap().lookup.next() else {
            return Ok(());
        };
        let ChannelActivation { owner, target, .. } = self.channel_activation.take().unwrap();
        let app = self.sessions[owner.slot].app.as_ref().unwrap();
        let missing = app
            .chat
            .channel(&target.workspace_id, &target.channel_id)
            .is_none();
        let summary = match result {
            Ok(summary) => summary,
            Err(error) => {
                self.app()
                    .report_failure("The original channel message could not be opened.", &error);
                return Ok(());
            }
        };
        if (missing && summary.is_none())
            || !app
                .registry
                .workspaces
                .iter()
                .any(|workspace| workspace.id == target.workspace_id)
        {
            self.app_mut()
                .notify("The original channel is no longer available.".into());
            return Ok(());
        }
        self.select(owner.slot, size)?;
        if self.selected != owner.slot {
            return Ok(());
        }
        let app = self.app_mut();
        if missing && let Some(summary) = summary {
            app.chat.upsert(summary);
        }
        app.leave_sidebar();
        let opened = app.open_chat(
            target.workspace_id.clone(),
            Some(super::chat::Jump {
                workspace: target.workspace_id,
                channel: target.channel_id,
                message: target.message_id,
                sequence: target.sequence,
            }),
        );
        if let Err(error) = opened {
            app.report_failure("Couldn't open the workspace chat.", &error);
        }
        Ok(())
    }

    /// Returns whether the caller should rebuild input geometry before dispatching more events.
    pub(super) fn notification_reply(
        &mut self,
        response: &[u8],
        terminal: &mut TerminalGuard,
        out: &mut impl Write,
        size: Size,
    ) -> Result<bool> {
        let Some(notification::Reply::Activated { id }) =
            terminal.notification_reply(response, Instant::now())
        else {
            return Ok(false);
        };
        let Some(target) = self.desktop.take(id) else {
            return Ok(false);
        };
        self.channel_activation = None;
        terminal.close_notification(out, id)?;
        let source = match target.source {
            NotificationSource::Pane(source) => source,
            NotificationSource::Channel(channel) => {
                self.start_channel_activation(target.owner, channel);
                // Dispatch the rest of this input batch before completion can change focus.
                return Ok(false);
            }
            NotificationSource::Session(source) => {
                let current = self.sessions.get(target.owner.slot).is_some_and(|session| {
                    session.present
                        && session.generation == target.owner.generation
                        && session.owner.as_ref().is_some_and(|attachment| {
                            crate::desktop::source_session_is_current(
                                &source.session,
                                attachment.info(),
                            )
                        })
                });
                if !current {
                    self.app_mut()
                        .notify("Notification source is no longer available".into());
                }
                // Session-wide aggregate alerts have no pane or workspace to open.
                return Ok(false);
            }
        };
        let current = self.sessions.get(target.owner.slot).is_some_and(|session| {
            session.present
                && session.generation == target.owner.generation
                && session
                    .owner
                    .as_ref()
                    .zip(session.app.as_ref())
                    .is_some_and(|(attachment, app)| {
                        app.registry
                            .panes
                            .iter()
                            .find(|pane| pane.id == source.pane_id)
                            .is_some_and(|pane| {
                                crate::desktop::source_is_current(&source, attachment.info(), pane)
                            })
                    })
        });
        if !current {
            self.app_mut()
                .notify("Notification source is no longer available".into());
        } else if !self.app().session_navigation_allowed() {
            self.app_mut()
                .notify("Close the active dialog before opening the notification source".into());
        } else if let Some(workspace) = source.workspace_id {
            self.dispatch_tree(
                crate::tree::Target {
                    owner: target.owner,
                    node: crate::tree::Node::Native(SidebarTarget::Pane {
                        workspace,
                        pane: source.pane_id,
                    }),
                },
                crate::keyguide::Action::ActivateSelected,
                size,
                false,
            )?;
        } else {
            self.app_mut()
                .notify("Notification source has no workspace".into());
        }
        Ok(true)
    }

    pub(super) fn composer_paste_wire_active(&self) -> bool {
        self.sessions.iter().any(|session| {
            session
                .app
                .as_ref()
                .and_then(|app| app.composer_paste.as_ref())
                .is_some_and(composer_paste::Capture::wire_active)
        })
    }

    pub(super) fn route_device_reply(
        &mut self,
        response: &[u8],
        out: &mut impl Write,
    ) -> Result<bool> {
        if !response.starts_with(b"5522;") {
            return Ok(false);
        }
        match clipboard_reply_origin(response) {
            Some(ClipboardReplyOrigin::Request(id)) => {
                if let Some((index, generation)) = physical_origin(id)
                    && let Some(app) = self.device_owner(TreeOwner {
                        slot: index,
                        generation,
                    })
                {
                    if composer_paste::owns_request(id) {
                        app.composer_paste_read(response);
                    } else {
                        let result = app.device_reply(response);
                        app.scope_input_result(result)?;
                    }
                }
            }
            Some(ClipboardReplyOrigin::Offer { password, start }) => {
                if let Some(origin) = self
                    .offer_origins
                    .iter()
                    .find(|origin| origin.password == password)
                {
                    let (owner, destination) = (origin.owner, origin.destination);
                    if !start && let Some(app) = self.device_owner(owner) {
                        match destination {
                            PasteDestination::Composer => {
                                app.composer_paste_offer(password, response, out);
                            }
                            PasteDestination::Pane => {
                                let result = app.device_reply(response);
                                app.scope_input_result(result)?;
                            }
                            PasteDestination::Ignore => {}
                        }
                    }
                } else if start && password.len() <= 172 {
                    let owner = self.current_owner();
                    let composer_busy = self.composer_paste_wire_active();
                    let pane_busy = self.sessions.iter().any(|session| {
                        session
                            .app
                            .as_ref()
                            .is_some_and(|app| app.paste_offer.is_some() || app.consent.is_some())
                    });
                    let mut destination = PasteDestination::Ignore;
                    if let Some(app) = self.device_owner(owner) {
                        if app.chat_active() {
                            app.composer_paste_start(response, composer_busy || pane_busy);
                            destination = PasteDestination::Composer;
                        } else if composer_busy {
                            app.notify(
                                "Clipboard exchange busy; pane paste was not started".into(),
                            );
                        } else {
                            destination = PasteDestination::Pane;
                            let result = app.device_reply(response);
                            app.scope_input_result(result)?;
                        }
                    }
                    // Keep retired tokens as tombstones: nobody takes over an
                    // offer after a switch, cancellation, malformed reply or EOF.
                    if self.offer_origins.len() >= 128 {
                        self.offer_origins.pop_front();
                    }
                    self.offer_origins.push_back(OfferOrigin {
                        password: password.into(),
                        owner,
                        destination,
                    });
                }
            }
            None => {}
        }
        Ok(true)
    }

    fn device_owner(&mut self, owner: TreeOwner) -> Option<&mut App> {
        self.sessions
            .get_mut(owner.slot)
            .filter(|session| {
                session.present
                    && session.generation == owner.generation
                    && session.stop != StopState::Pending
            })?
            .app
            .as_mut()
    }

    /// Key releases are addressed to the exact original view, even after a
    /// sidebar switch. A retired generation consumes its release as a tombstone.
    pub fn route_release(&mut self, event: &ClientEvent, size: Size) -> Result<bool> {
        self.remember_origins();
        if matches!(event, ClientEvent::Reply(reply) if reply == b"focus;out") {
            // Unlike selecting another session, losing the physical terminal
            // can lose every outstanding hardware key-up, including the keys
            // owned by an inactive attachment's retiring view.
            for session in &mut self.sessions {
                if let Some(app) = session.app.as_mut() {
                    let cancelled = app.cancel_held_keys();
                    if let Err(error) = app.scope_input_result(cancelled) {
                        app.notify(format!("Held-key cleanup failed: {error:#}"));
                    }
                }
            }
            self.offline.physical_display_modifiers = 0;
        }
        if self.pointer_tombstone {
            match event {
                ClientEvent::Mouse { button, action, .. }
                    if !matches!(
                        button,
                        MouseButton::WheelUp
                            | MouseButton::WheelDown
                            | MouseButton::WheelLeft
                            | MouseButton::WheelRight
                    ) =>
                {
                    if *action == MouseAction::Release {
                        self.pointer_tombstone = false;
                    }
                    return Ok(true);
                }
                ClientEvent::Legacy(InputEvent::Mouse(mouse))
                    if !mouse
                        .mouse_buttons
                        .intersects(MouseButtons::VERT_WHEEL | MouseButtons::HORZ_WHEEL) =>
                {
                    if !mouse
                        .mouse_buttons
                        .intersects(MouseButtons::LEFT | MouseButtons::MIDDLE | MouseButtons::RIGHT)
                    {
                        self.pointer_tombstone = false;
                    }
                    return Ok(true);
                }
                _ => {}
            }
        }
        let key = match event {
            ClientEvent::Reply(reply) => reply.strip_prefix(b"key;").map(kitty_key).transpose()?,
            ClientEvent::Legacy(InputEvent::Key(key)) => Some(key_event(key.clone())),
            _ => None,
        };
        if self.channel_activation.is_some()
            && (key
                .as_ref()
                .is_some_and(|key| key.action != KeyAction::Release)
                || matches!(
                    event,
                    ClientEvent::Mouse {
                        action: MouseAction::Press,
                        ..
                    } | ClientEvent::Legacy(InputEvent::Paste(_))
                )
                || matches!(event, ClientEvent::Legacy(InputEvent::Mouse(mouse))
                    if !mouse.mouse_buttons.is_empty()))
        {
            self.channel_activation = None;
        }
        if let Some(key) = key {
            if matches!(event, ClientEvent::Reply(_))
                && let Some(index) = super::graphical_input::modifier_index(&key.key)
            {
                self.app_mut().observe_display_modifier(&key, index);
            }
            match key.action {
                KeyAction::Press => {
                    if let Some((index, generation)) = self.release_owners.get(&key.key).copied() {
                        if let Some(session) = self.sessions.get_mut(index)
                            && session.present
                            && session.generation == generation
                            && let Some(app) = session.app.as_mut()
                        {
                            let cancelled = app.cancel_held_key(&key.key);
                            app.scope_input_result(cancelled)?;
                            if app.held.contains_key(&key.key) {
                                // A fresh press cannot replace an older owner
                                // whose cleanup has not yet entered its FIFO.
                                app.notify(
                                    "Previous key release is awaiting input admission".into(),
                                );
                                return Ok(true);
                            }
                        }
                        self.release_owners.remove(&key.key);
                    }
                }
                KeyAction::Repeat => {
                    if let Some((index, generation)) = self.release_owners.get(&key.key)
                        && (*index != self.selected
                            || self.sessions.get(*index).is_none_or(|session| {
                                !session.present
                                    || session.generation != *generation
                                    || session.app.as_ref().is_none_or(|app| {
                                        app.held.get(&key.key).is_none_or(|held| held.pending)
                                    })
                            }))
                    {
                        return Ok(true);
                    }
                }
                KeyAction::Release => {
                    if let Some((name, (index, generation))) =
                        self.release_owners.remove_entry(&key.key)
                        && (index != self.selected
                            || self.sessions.get(index).is_none_or(|session| {
                                !session.present
                                    || session.generation != generation
                                    || session.app.is_none()
                            }))
                    {
                        if let Some(session) = self.sessions.get_mut(index)
                            && session.present
                            && session.generation == generation
                            && let Some(app) = session.app.as_mut()
                        {
                            let result = app.key(key, &mut io::sink(), size, &[]);
                            if let Err(error) = result {
                                app.notify(format!("{error:#}"));
                            }
                            if app.held.contains_key(&name) {
                                self.release_owners.insert(name, (index, generation));
                            }
                        }
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    pub fn finish(mut self) -> Result<()> {
        self.channel_activation = None;
        for app in self
            .sessions
            .iter_mut()
            .filter_map(|session| session.app.as_mut())
        {
            app.chat.widgets().retire_all();
            app.chat.cancel_file_action();
        }
        let replacement = self.jobs.scope()?;
        let jobs = std::mem::replace(&mut self.jobs, replacement);
        let mut stop_result = self.stop_error.take().map_or(Ok(()), Err);
        match jobs.finish() {
            Ok(completions) => {
                for completion in completions {
                    if completion.key == PROBE {
                        continue;
                    }
                    let pending = self.stops.remove(&completion.key);
                    let result = match completion.result {
                        Ok(Background::SessionStop(result)) => result,
                        Ok(_) => Err(anyhow::anyhow!(
                            "session stop returned an unrelated receipt"
                        )),
                        Err(error) => Err(transport::mark_outcome_unknown(error)),
                    };
                    if result.is_ok()
                        && let Some(pending) = pending
                        && let Some(session) = self.sessions.get_mut(pending.target.owner.slot)
                        && session.generation == pending.target.owner.generation
                        && let Some(owner) = &mut session.owner
                    {
                        owner.close_for_shutdown();
                    }
                    accumulate_cleanup(&mut stop_result, result);
                }
            }
            Err(error) => accumulate_cleanup(&mut stop_result, Err(error)),
        }
        for session in &mut self.sessions {
            if session.owner.is_none() {
                session.cancellation.cancel();
            }
        }
        let mut result = stop_result;
        for session in &mut self.sessions {
            if let Some(mut owner) = session.owner.take() {
                if let Some(app) = session.app.take() {
                    accumulate_cleanup(&mut result, finish_app(app, &mut owner));
                } else {
                    accumulate_cleanup(&mut result, owner.detach());
                }
            }
            session.cancellation.cancel();
        }
        // No input/render work remains. Cancelled admissions can only retire;
        // their owners are never activated or installed during shutdown.
        match self.connections.take().unwrap().finish() {
            Ok(completions) => {
                for completion in completions {
                    let completion = Completion::from_job(completion)?;
                    self.admissions
                        .remove(&(completion.attachment, completion.generation));
                    if let Ok(admission) = completion.result {
                        self.retire_admission(
                            completion.attachment,
                            completion.generation,
                            admission,
                        )?;
                    }
                }
            }
            Err(error) => accumulate_cleanup(&mut result, Err(error)),
        }
        match self.retirement_jobs.take().unwrap().finish() {
            Ok(completions) => {
                for completion in completions {
                    accumulate_cleanup(&mut result, self.complete_retirement(completion));
                }
            }
            Err(error) => accumulate_cleanup(&mut result, Err(error)),
        }
        result
    }
}

impl Drop for Coordinator {
    fn drop(&mut self) {
        for session in &mut self.sessions {
            session.cancellation.cancel();
            if let Some(owner) = &mut session.owner {
                owner.cancel();
            }
        }
    }
}

async fn find_notification_channel(
    endpoint: &Endpoint,
    cancellation: &CancellationToken,
    workspace_id: String,
    channel_id: &ChannelId,
) -> Result<ChannelSummary> {
    let mut after = None;
    loop {
        let Payload::Channels(ChannelResponse::Listed {
            channels,
            next_after,
        }) = endpoint
            .checked_observation_payload_async(
                Operation::Channels {
                    request: ChannelRequest::List {
                        workspace_id: workspace_id.clone(),
                        after: after.clone(),
                        limit: MAX_PAGE_LIMIT,
                    },
                },
                cancellation,
            )
            .await?
        else {
            bail!("unexpected channel list response");
        };
        if let Some(summary) = channels
            .into_iter()
            .find(|summary| summary.id == *channel_id && summary.workspace_id == workspace_id)
        {
            return Ok(summary);
        }
        let Some(next) = next_after.filter(|next| next < channel_id) else {
            bail!("the original channel is no longer available");
        };
        anyhow::ensure!(
            after.as_ref().is_none_or(|after| after < &next),
            "channel list did not advance",
        );
        after = Some(next);
    }
}

fn cancel_admission(owner: &mut Attachment, error: anyhow::Error) -> anyhow::Error {
    owner.cancel();
    match owner.detach() {
        Ok(()) => error,
        Err(cleanup) => error.context(format!("owned connection cleanup also failed: {cleanup:#}")),
    }
}

fn admission_available(active: usize, remote: usize, target_remote: bool) -> bool {
    active < CONNECTION_WORKERS && (!target_remote || remote < REMOTE_CONNECTION_WORKERS)
}

fn retry_delay(failures: u32) -> Duration {
    Duration::from_millis(500u64.saturating_mul(1u64 << failures.saturating_sub(1).min(6)))
        .min(Duration::from_secs(30))
}

fn validate_identity<'a>(
    expected: Option<&str>,
    candidate: &SessionInfo,
    mut owners: impl Iterator<Item = &'a SessionInfo>,
) -> Result<()> {
    if expected.is_some_and(|expected| expected != candidate.session_id) {
        return Err(IdentityRejection::Replacement.into());
    }
    // Only an exact live session instance establishes an alias; host identity is shared.
    if owners.any(|owner| {
        owner.daemon_id == candidate.daemon_id
            && owner.session_id == candidate.session_id
            && owner.session_instance_id == candidate.session_instance_id
    }) {
        return Err(IdentityRejection::Alias.into());
    }
    Ok(())
}

fn physical_origin(id: &str) -> Option<(usize, u64)> {
    let (attachment, rest) = id.strip_prefix('a')?.split_once('g')?;
    let (generation, _) = rest.split_once('_')?;
    Some((
        attachment.parse::<usize>().ok()?.checked_sub(1)?,
        generation.parse().ok()?,
    ))
}

fn transfer_terminal(from: &mut App, to: &mut App) {
    to.colors = std::mem::take(&mut from.colors);
    to.color_query_pending = std::mem::take(&mut from.color_query_pending);
    to.enhanced_supported = from.enhanced_supported;
    to.theme = from.theme;
    to.chrome_graphics_enabled = from.chrome_graphics_enabled;
    to.host_focused = from.host_focused;
    to.physical_display_modifiers = std::mem::take(&mut from.physical_display_modifiers);
    to.last_button = from.last_button;
    to.retired_overlay_button = from.retired_overlay_button.take();
    std::mem::swap(&mut from.state.suppressed, &mut to.state.suppressed);
    to.state.sidebar.preferred_columns = from.state.sidebar.preferred_columns;
    if from.theme_picker.is_some() {
        to.begin_modal();
        to.theme_picker = from.theme_picker.take();
    }
}

impl App {
    pub(super) fn device_reply(&mut self, response: &[u8]) -> Result<()> {
        if self.consent.is_none()
            && self.state.form.is_none()
            && (!self.search_open() || self.paste_offer.is_some())
            && (!self.resize_capturing() || self.paste_offer.is_some())
            && !self.options.read_only
            && self.options.clipboard_policy != "deny"
        {
            self.paste_reply(response)?;
        }
        if let Some(consent) = self.consent.as_mut().filter(|consent| consent.state.sent) {
            let native_id = std::mem::take(&mut consent.state.id);
            consent.state.id = format!("a{}g{}_{}", self.namespace.0, self.namespace.1, native_id);
            let answer = clipboard_packet(&mut consent.state, response);
            consent.state.id = native_id;
            match answer {
                Ok(Some(answer)) => self.finish_consent(answer)?,
                Ok(None) => {}
                Err(error) => {
                    if consent.state.paste {
                        let consent = self.consent.take().unwrap();
                        return Err(self.fail_paste(&consent.pane, &consent.view, error, 0));
                    }
                    self.finish_consent(ClipboardResponse::denied())?;
                }
            }
        }
        Ok(())
    }

    fn expire_devices(&mut self) -> Result<()> {
        self.expire_composer_paste(Instant::now());
        if self
            .paste_offer
            .as_ref()
            .is_some_and(|offer| offer.started.elapsed() > Duration::from_secs(4))
        {
            let result = self.abort_listing("enhanced paste listing timed out");
            self.scope_input_result(result)?;
        }
        if self
            .consent
            .as_ref()
            .is_some_and(|consent| consent.state.started.elapsed() > Duration::from_secs(4))
        {
            let result = self.finish_consent(ClipboardResponse::denied());
            self.scope_input_result(result)?;
        }
        Ok(())
    }

    pub(super) fn session_navigation_allowed(&self) -> bool {
        self.state.form.is_none()
            && self.sidebar_menu.is_none()
            && !self.picker_open()
            && !self.chat.dialog_open()
            && self
                .consent
                .as_ref()
                .is_none_or(|consent| consent.state.sent)
            && self.role_prompt().is_none()
            && self.pointer_capture.is_none()
            && !self.resize_capturing()
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        attach_fixture, fixture, hint_pane, key, paint_test_toasts, publish_test_tree, size,
    };
    use super::*;

    fn coordinator_fixture() -> (Coordinator, [updates::Capture; 2]) {
        let (mut first, first_input) = fixture();
        let (mut second, second_input) = fixture();
        attach_fixture(&mut first);
        attach_fixture(&mut second);
        second.backgrounded = true;
        second.host_focused = false;
        let targets = (0..2)
            .map(|index| {
                let mut session = pending_session(Instant::now());
                let SessionTarget::Remote(target) = &mut session.target else {
                    unreachable!();
                };
                target.session_name = format!("session-{index}");
                session.target
            })
            .collect();
        let mut coordinator = Coordinator::new(targets, first.options.clone(), size()).unwrap();
        for (index, mut app) in [first, second].into_iter().enumerate() {
            app.namespace = (index as u64 + 1, 1);
            let session = &mut coordinator.sessions[index];
            session.generation = 1;
            session.phase = Phase::Online;
            session.next_attempt = None;
            let mut registry = Pump::capture();
            registry.cancel();
            session.registry = Some(registry);
            session.app = Some(app);
        }
        (coordinator, [first_input, second_input])
    }

    /// Let this terminal confirm Kitty graphics.
    fn confirm_graphics(coordinator: &mut Coordinator) {
        let graphics = &mut coordinator.app_mut().colors.graphics;
        let query = String::from_utf8(graphics.begin()).unwrap();
        let id = &query[query.find("i=").unwrap() + 2..query.find(',').unwrap()];
        assert!(graphics.consume_tagged(format!("graphics;Gi={id};OK").as_bytes()));
    }

    #[test]
    fn a_painted_widget_gains_run_when_the_late_probe_answers() {
        let (mut coordinator, _input) = coordinator_fixture();
        coordinator.app_mut().chat.open_widget_post();
        confirm_graphics(&mut coordinator);
        let paint = |coordinator: &mut Coordinator| {
            let outer = Rect {
                x: 0,
                y: 0,
                width: 100,
                height: 40,
            };
            let screen = Size {
                cols: 100,
                rows: 40,
                ..size()
            };
            let backgrounds = [bkpr_protocol::ColorSource::Default; 3];
            let chat = &mut coordinator.app_mut().chat;
            let theme = Theme::default();
            chat.paint(outer, screen, &theme, false, true, true, backgrounds);
            chat.offers_run()
        };
        let (release, held) = std::sync::mpsc::channel::<()>();
        coordinator.offer_widgets(move || {
            held.recv().unwrap();
            super::super::inline_widget::ready("/nonexistent/host")
        });
        for _ in 0..3 {
            coordinator.tick(size()).unwrap();
            assert!(!paint(&mut coordinator));
        }
        release.send(()).unwrap();
        // Nothing listens for the session's report, and Run doesn't wait for it.
        let end = Instant::now() + Duration::from_secs(5);
        while !paint(&mut coordinator) {
            assert!(Instant::now() < end, "Run never appeared");
            std::thread::sleep(Duration::from_millis(1));
            coordinator.tick(size()).unwrap();
        }
    }

    #[test]
    fn every_attached_session_hears_whether_this_terminal_shows_widgets() {
        let (mut coordinator, _input) = coordinator_fixture();
        let directory = tempfile::tempdir().unwrap();
        let listen = |app: &mut App, name: &str| {
            let socket = directory.path().join(name);
            let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
            listener.set_nonblocking(true).unwrap();
            app.socket = transport::Endpoint::unmanaged(&socket);
            listener
        };
        let mut listeners: Vec<_> = (0..2)
            .map(|index| {
                let app = coordinator.sessions[index].app.as_mut().unwrap();
                listen(app, &format!("session-{index}"))
            })
            .collect();
        let told = |coordinator: &mut Coordinator, listener: &std::os::unix::net::UnixListener| {
            for _ in 0..300 {
                coordinator.offer_widgets(|| panic!("already known"));
                for session in &mut coordinator.sessions {
                    if let Some(app) = &mut session.app {
                        app.complete_background().unwrap();
                    }
                }
                if let Ok((mut stream, _)) = listener.accept() {
                    stream.set_nonblocking(false).unwrap();
                    let request = transport::test_wire::read_request(&mut stream).unwrap();
                    let Operation::ClientActivate {
                        detach_others: false,
                        agent_socket: None,
                        widgets,
                    } = request.operation
                    else {
                        panic!("expected the widget report");
                    };
                    return Some(widgets);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            None
        };
        coordinator.widgets = super::super::inline_widget::ready("/nonexistent/host");
        // Nothing is said before the terminal answers.
        assert_eq!(told(&mut coordinator, &listeners[0]), None);
        confirm_graphics(&mut coordinator);
        // The second session was never shown.
        assert_eq!(told(&mut coordinator, &listeners[0]), Some(true));
        assert_eq!(told(&mut coordinator, &listeners[1]), Some(true));
        // Showing it moves the terminal's answers there, and says nothing new.
        coordinator.select(1, size()).unwrap();
        for listener in &listeners {
            assert_eq!(told(&mut coordinator, listener), None);
        }
        // The first one, now in the background, comes back with a new attachment.
        let (mut app, _capture) = fixture();
        app.backgrounded = true;
        listeners[0] = listen(&mut app, "again");
        coordinator.sessions[0].app = Some(app);
        assert_eq!(told(&mut coordinator, &listeners[0]), Some(true));
        assert_eq!(told(&mut coordinator, &listeners[1]), None);
        // A terminal that lost its graphics takes the offer back everywhere.
        coordinator.app_mut().colors.graphics.begin();
        let late = Instant::now() + Duration::from_secs(3);
        assert!(coordinator.app_mut().colors.graphics.expire(late));
        assert_eq!(told(&mut coordinator, &listeners[0]), Some(false));
        assert_eq!(told(&mut coordinator, &listeners[1]), Some(false));
    }

    /// Other cleanup can take long, and a widget must not go on drawing or running its
    /// script meanwhile. Here it never ends before the widget does.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_widget_ends_before_the_rest_of_its_session_or_client() {
        use crate::app::inline_widget::REPORT;
        use std::{io::Read, sync::mpsc};
        // Work that waits for the widget to end, and says whether it did.
        let slow = |peer: std::os::unix::net::UnixStream| {
            let (tell, told) = mpsc::channel();
            let wait = move || {
                let _ = tell.send(matches!((&peer).read(&mut [0]), Ok(0)));
            };
            (wait, told)
        };

        // Its connection fails while both workers still retire earlier ones.
        let (mut coordinator, _input) = coordinator_fixture();
        let peer = coordinator.app_mut().chat.run_unanswered_widget();
        let (client, _, backend, _lifetime) = super::super::tests::remote_test_client();
        drop(backend);
        coordinator.sessions[0].owner = Some(Attachment::Local(client));
        let mut busy = Vec::new();
        for index in 0..2 {
            let (release, held) = mpsc::channel::<()>();
            let retirements = coordinator.retirement_jobs.as_mut().unwrap();
            retirements
                .submit(format!("busy:{index}"), move || {
                    let _ = held.recv();
                    Ok(Retirement { error: None })
                })
                .unwrap();
            busy.push(release);
        }
        coordinator.retire_current(0, false).unwrap();
        let (wait, told) = slow(peer);
        wait();
        assert!(told.recv().unwrap(), "a failed connection");
        drop(busy);

        // The client ends while a job of its own still runs.
        let (mut coordinator, _input) = coordinator_fixture();
        let (wait, told) = slow(coordinator.app_mut().chat.run_unanswered_widget());
        let job = move || {
            wait();
            Ok(Background::WidgetPrograms(Support::Missing))
        };
        coordinator.jobs.submit(PROBE.into(), job).unwrap();
        let _ = coordinator.finish();
        assert!(told.recv().unwrap(), "the end of the client");

        // The same for a job of the session.
        let (mut app, _input) = fixture();
        let (wait, told) = slow(app.chat.run_unanswered_widget());
        let job = move || {
            wait();
            Ok(Background::WidgetReport)
        };
        app.jobs.submit(REPORT.into(), job).unwrap();
        let (client, _, backend, _lifetime) = super::super::tests::remote_test_client();
        drop(backend);
        let _ = finish_app(app, &mut Attachment::Local(client));
        assert!(told.recv().unwrap(), "the end of a session");
    }

    #[test]
    fn retiring_attachment_withdraws_all_hint_cards() {
        let (mut coordinator, _input) = coordinator_fixture();
        let app = coordinator.sessions[0].app.as_mut().unwrap();
        app.registry.panes = vec![hint_pane(
            "retire-hint-pane",
            HarnessKind::Claude,
            601,
            "retire-birth",
            Some(false),
        )];
        app.registry.revision += 1;
        app.present_harness_hints(true);
        paint_test_toasts(app, size());
        let toasts = Arc::clone(&app.toasts);
        assert!(!toasts.lock().unwrap().is_empty());
        coordinator.retire_current(0, false).unwrap();
        assert!(toasts.lock().unwrap().is_empty());
    }

    #[test]
    fn switching_sessions_clears_the_backgrounded_controller_zoom() {
        let (mut coordinator, _input) = coordinator_fixture();
        let app = coordinator.sessions[0].app.as_mut().unwrap();
        let leaf = |pane_id: &str| LayoutNode::Leaf {
            pane_id: pane_id.into(),
        };
        app.registry.workspaces = vec![Workspace {
            id: "workspace".into(),
            name: "Workspace".into(),
            revision: 1,
            windows: vec![Window {
                id: "window".into(),
                name: "Window".into(),
                revision: 1,
                layout: Some(LayoutNode::Split {
                    axis: Axis::Horizontal,
                    ratio: 500,
                    first: Box::new(leaf("focused-pane")),
                    second: Box::new(leaf("other")),
                }),
            }],
        }];
        app.registry.panes[0].workspace_id = Some("workspace".into());
        app.registry.panes[0].window_id = Some("window".into());
        app.state = Controller::new(&app.registry);
        app.toggle_zoom().unwrap();
        assert!(app.state.zoomed());
        // A chat popup shares the catalog revision it was painted from.
        let owner = app.tree_owner();
        app.registry.chat_panes = vec![bkpr_protocol::ChatPaneInfo {
            id: "chat".into(),
            workspace_id: "workspace".into(),
            window_id: "window".into(),
        }];
        publish_test_tree(app);
        let revision = {
            let mut tree = app.tree.lock().unwrap();
            tree.set_chat_lines(owner, Default::default());
            let target = crate::tree::Target {
                owner,
                node: crate::tree::Node::Native(crate::controller::SidebarTarget::Pane {
                    workspace: "workspace".into(),
                    pane: "chat".into(),
                }),
            };
            app.popover
                .paint_tree(&tree, Some(&target), 3..5, 24, size())
                .unwrap();
            let revision = Arc::downgrade(tree.chat_lines(owner).unwrap());
            tree.clear_chat_lines(owner);
            revision
        };
        assert!(revision.upgrade().is_some());
        coordinator.select(1, size()).unwrap();
        assert!(revision.upgrade().is_none(), "a background popup kept it");
        assert_eq!(
            coordinator.sessions[0]
                .app
                .as_ref()
                .unwrap()
                .state
                .zoom_pane(),
            None
        );
        coordinator.select(0, size()).unwrap();
        assert_eq!(
            coordinator.sessions[0]
                .app
                .as_ref()
                .unwrap()
                .state
                .zoom_pane(),
            None
        );
    }

    #[test]
    fn reconnect_restores_navigation_after_failed_retry_without_leaking_to_another_session() {
        let (mut coordinator, _input) = coordinator_fixture();
        let app = coordinator.sessions[0].app.as_mut().unwrap();
        let leaf = |pane_id: &str| LayoutNode::Leaf {
            pane_id: pane_id.into(),
        };
        let window = |id: &str, layout| Window {
            id: id.into(),
            name: id.into(),
            revision: 1,
            layout: Some(layout),
        };
        app.registry.workspaces.push(Workspace {
            id: "workspace".into(),
            name: "Workspace".into(),
            revision: 1,
            windows: vec![
                window("first", leaf("focused-pane")),
                window(
                    "later",
                    LayoutNode::Split {
                        axis: Axis::Horizontal,
                        ratio: 500,
                        first: Box::new(leaf("left")),
                        second: Box::new(leaf("right")),
                    },
                ),
            ],
        });
        app.registry.panes[0].workspace_id = Some("workspace".into());
        app.registry.panes[0].window_id = Some("first".into());
        for id in ["left", "right"] {
            let mut pane = app.registry.panes[0].clone();
            pane.id = id.into();
            pane.window_id = Some("later".into());
            app.registry.panes.push(pane);
        }
        let registry = app.registry.clone();
        app.state.reconcile(&registry);
        app.state.switch_window("later".into(), &registry);
        app.state.focus("right".into());
        coordinator
            .fail(0, anyhow::anyhow!("transport lost"))
            .unwrap();
        coordinator.sessions[0]
            .queue_reconnect(Instant::now())
            .unwrap();
        coordinator
            .fail(0, anyhow::anyhow!("SSH unavailable"))
            .unwrap();

        let other = coordinator.sessions[1].initial_controller(&registry);
        assert_eq!(other.current_window(&registry).unwrap().id, "first");
        let restored = coordinator.sessions[0].initial_controller(&registry);
        assert_eq!(restored.current_window(&registry).unwrap().id, "later");
        assert_eq!(restored.focused.as_deref(), Some("right"));
    }

    fn composer_channels(app: &mut App) -> (ChannelId, ChannelId) {
        use bkpr_protocol::channels::{ChannelSettings, MembershipMode};
        let first = ChannelId("first".into());
        let second = ChannelId("second".into());
        app.state.sidebar.active = false;
        app.chat.replace_catalog(
            [first.clone(), second.clone()]
                .into_iter()
                .map(|id| {
                    (
                        id.clone(),
                        ChannelSummary {
                            name: format!("#{}", id.0),
                            id,
                            workspace_id: "workspace".into(),
                            membership: MembershipMode::WorkspaceWide,
                            settings: ChannelSettings::default(),
                            last_sequence: 0,
                            read_through: 0,
                            unread_attention: false,
                            direct: false,
                            role_thread: None,
                            unread_attention_count: 0,
                        },
                    )
                })
                .collect(),
        );
        activate_composer(app, &first);
        (first, second)
    }

    #[test]
    fn opening_the_chat_from_the_menu_closes_a_channel_chooser_but_not_an_editor() {
        for editor in [false, true] {
            let (mut coordinator, _capture) = coordinator_fixture();
            composer_channels(coordinator.app_mut());
            let app = coordinator.app_mut();
            if editor {
                let mut create = key("KeyN");
                create.modifiers = 2;
                app.key(create, &mut io::sink(), size(), &[]).unwrap();
            } else {
                app.chat.set_channel_chooser(true);
            }
            assert!(app.chat.dialog_open());
            assert_eq!(app.chat.editor_open(), editor);
            let target = crate::tree::Target {
                owner: coordinator.current_owner(),
                node: crate::tree::Node::Native(SidebarTarget::Workspace("workspace".into())),
            };
            coordinator
                .dispatch_tree(target, crate::keyguide::Action::OpenChat, size(), false)
                .unwrap();
            let app = coordinator.app();
            assert_eq!(app.chat.dialog_open(), editor);
            assert!(app.chat_active());
        }
    }

    fn activate_composer(app: &mut App, channel: &ChannelId) {
        crate::app::tests::show_chat(app, "workspace");
        app.chat.jump(crate::app::chat::Jump {
            workspace: "workspace".into(),
            channel: channel.clone(),
            message: bkpr_protocol::channels::MessageId("unused".into()),
            sequence: 0,
        });
    }

    fn offer(
        coordinator: &mut Coordinator,
        token: &str,
        status: &str,
        suffix: &str,
        out: &mut impl Write,
    ) {
        let packet = format!("5522;type=read:status={status}:pw={token}{suffix}");
        assert!(
            coordinator
                .route_device_reply(packet.as_bytes(), out)
                .unwrap()
        );
    }

    fn clipboard_read(coordinator: &mut Coordinator, id: &str, status: &str, suffix: &str) {
        let packet = format!("5522;type=read:status={status}:id={id}{suffix}");
        assert!(
            coordinator
                .route_device_reply(packet.as_bytes(), &mut io::sink())
                .unwrap()
        );
    }

    fn request_id(output: &[u8], token: &str, mime: &str) -> String {
        let output = std::str::from_utf8(output).unwrap();
        let (id, metadata) = output
            .strip_prefix("\x1b]5522;type=read:id=")
            .unwrap()
            .split_once(':')
            .unwrap();
        assert_eq!(
            metadata,
            format!("name=UGFzdGUgZXZlbnQ=:pw={token};{mime}\x1b\\")
        );
        id.into()
    }

    #[test]
    fn composer_paste_offer_survives_channel_and_session_switches_as_literal_text() {
        let (mut coordinator, [first_input, second_input]) = coordinator_fixture();
        let (first, second) = composer_channels(coordinator.app_mut());
        let token = "cHc=";
        let mut out = Vec::new();
        offer(&mut coordinator, token, "OK", "", &mut out);
        assert!(coordinator.composer_paste_wire_active());
        activate_composer(coordinator.app_mut(), &second);
        coordinator.select(1, size()).unwrap();
        take_operations(&first_input);
        take_operations(&second_input);
        offer(
            &mut coordinator,
            token,
            "DATA",
            ":mime=Lg==;dGV4dC9wbGFpbg==",
            &mut out,
        );
        offer(&mut coordinator, token, "DONE", "", &mut out);
        let id = request_id(&out, token, "dGV4dC9wbGFpbg==");
        clipboard_read(&mut coordinator, &id, "OK", "");
        clipboard_read(
            &mut coordinator,
            &id,
            "DATA",
            ":mime=dGV4dC9wbGFpbg==;QGFnZW50IC90bXAvY2Fmw6kudHh0",
        );
        clipboard_read(&mut coordinator, &id, "DONE", "");
        assert!(!coordinator.composer_paste_wire_active());
        assert!(first_input.try_recv().is_err());
        assert!(second_input.try_recv().is_err());

        let original = coordinator.sessions[0].app.as_mut().unwrap();
        assert!(matches!(
            original.chat.key(&key("Enter"), false),
            chat::Effect::None
        ));
        activate_composer(original, &first);
        let chat::Effect::Submit(
            _,
            chat::Job::Request(ChannelRequest::PostUser {
                channel_id,
                post,
                bindings,
            }),
        ) = original.chat.key(&key("Enter"), false)
        else {
            panic!("the paste should make a text-only post in the original channel");
        };
        assert_eq!(channel_id, first);
        assert_eq!(post.text, "@agent /tmp/café.txt");
        assert!(bindings.is_empty() && post.mentions.is_empty() && post.attachments.is_empty());
    }

    #[test]
    fn composer_paste_cancel_consumes_late_packets_and_fences_a_ready_spool() {
        let (mut coordinator, [first_input, second_input]) = coordinator_fixture();
        composer_channels(coordinator.app_mut());
        let token = "cHc=";
        let mut out = Vec::new();
        offer(&mut coordinator, token, "OK", "", &mut out);
        // An image and alternate text are offered; only the PNG is requested.
        offer(
            &mut coordinator,
            token,
            "DATA",
            ":mime=Lg==;dGV4dC9wbGFpbiBpbWFnZS9wbmc=",
            &mut out,
        );
        offer(&mut coordinator, token, "DONE", "", &mut out);
        let id = request_id(&out, token, "aW1hZ2UvcG5n");
        clipboard_read(&mut coordinator, &id, "OK", "");
        clipboard_read(&mut coordinator, &id, "DATA", ":mime=aW1hZ2UvcG5n;AAECAw==");
        clipboard_read(&mut coordinator, &id, "DONE", "");
        let app = coordinator.app_mut();
        let jobs = std::mem::replace(&mut app.jobs, jobs::Scope::new(1).unwrap());
        let completed = jobs.finish().unwrap().into_iter().next().unwrap();
        assert!(
            matches!(&completed.result, Ok(Background::ComposerPaste(files))
            if files.len() == 1 && files[0].name() == "clipboard.png" && files[0].size() == 4)
        );
        app.key(key("Escape"), &mut io::sink(), size(), &[])
            .unwrap();
        assert!(app.composer_paste.is_none());

        // A new gesture may start before the ready result is dispatched.
        offer(&mut coordinator, "bmV3", "OK", "", &mut io::sink());
        coordinator.app_mut().complete_composer_paste(completed);
        assert!(coordinator.composer_paste_wire_active());
        coordinator
            .app_mut()
            .key(key("Escape"), &mut io::sink(), size(), &[])
            .unwrap();
        assert!(matches!(
            coordinator.app_mut().chat.key(&key("Enter"), false),
            chat::Effect::None
        ));
        coordinator.select(1, size()).unwrap();
        take_operations(&first_input);
        take_operations(&second_input);
        offer(&mut coordinator, token, "DONE", "", &mut io::sink());
        clipboard_read(&mut coordinator, &id, "DATA", ":mime=aW1hZ2UvcG5n;BAUG");
        clipboard_read(&mut coordinator, &id, "DONE", "");
        assert!(first_input.try_recv().is_err());
        assert!(second_input.try_recv().is_err());
    }

    #[test]
    fn expired_composer_listing_cannot_restart_from_late_offer_packets() {
        let (mut coordinator, _) = coordinator_fixture();
        composer_channels(coordinator.app_mut());
        let mut out = Vec::new();
        offer(&mut coordinator, "cHc=", "OK", "", &mut out);
        let app = coordinator.app_mut();
        let deadline = app.composer_paste.as_ref().unwrap().deadline();
        app.expire_composer_paste(deadline);
        assert!(app.composer_paste.is_none());
        offer(&mut coordinator, "cHc=", "OK", "", &mut out);
        offer(
            &mut coordinator,
            "cHc=",
            "DATA",
            ":mime=Lg==;dGV4dC9wbGFpbg==",
            &mut out,
        );
        offer(&mut coordinator, "cHc=", "DONE", "", &mut out);
        assert!(out.is_empty());
        assert!(coordinator.app().composer_paste.is_none());
    }

    fn take_operations(capture: &updates::Capture) -> Vec<Operation> {
        std::iter::from_fn(|| capture.try_recv().ok()).collect()
    }

    fn physical_key(action: KeyAction) -> ClientEvent {
        let action = match action {
            KeyAction::Press => 1,
            KeyAction::Repeat => 2,
            KeyAction::Release => 3,
        };
        ClientEvent::Reply(format!("key;97;1:{action}").into_bytes())
    }

    #[test]
    fn uncached_notification_opens_only_the_verified_target_without_stealing_new_focus() {
        use bkpr_protocol::{
            ChannelAttentionKind,
            channels::{
                ChannelMessage, MembershipMode, MessageId, MessageSummary, Participant,
                ParticipantId, ParticipantKind, PostIntent,
            },
        };
        use std::os::unix::net::{UnixListener, UnixStream};

        fn wait_readable(fd: std::os::fd::RawFd) {
            let mut ready = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            assert_eq!(unsafe { libc::poll(&mut ready, 1, 3_000) }, 1);
        }

        for (sequence, newer_input, replace_generation) in [
            (7, false, false),
            (8, false, false),
            (7, true, false),
            (7, false, true),
        ] {
            let (mut coordinator, _captures) = coordinator_fixture();
            let owner = crate::tree::Owner {
                slot: 1,
                generation: 1,
            };
            let target = ChannelNotificationSource {
                session: SessionInfo {
                    name: "channel-owner".into(),
                    session_id: "channel-owner-id".into(),
                    daemon_id: "channel-daemon".into(),
                    session_instance_id: "channel-instance".into(),
                },
                workspace_id: "channel-workspace".into(),
                channel_id: ChannelId("channel-2".into()),
                message_id: MessageId("message-7".into()),
                sequence: 7,
                intent: ChannelAttentionKind::Question,
            };
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("channel.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let expected = target.clone();
            let server = std::thread::spawn(move || {
                let accept = || {
                    wait_readable(listener.as_raw_fd());
                    let (stream, _) = listener.accept().unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(3)))
                        .unwrap();
                    stream
                };
                let reply = |stream: &mut UnixStream, payload: Payload| {
                    transport::test_wire::write_response(
                        stream,
                        &Response {
                            version: PROTOCOL_VERSION,
                            ok: true,
                            result: Some(payload),
                            error: None,
                            failure: None,
                        },
                    )
                    .unwrap();
                };
                let mut probe = accept();
                assert!(matches!(
                    transport::test_wire::read_request(&mut probe)
                        .unwrap()
                        .operation,
                    Operation::SessionInfo
                ));
                reply(
                    &mut probe,
                    serde_json::json!({"session": expected.session}).into(),
                );
                let mut lifetime = accept();
                assert!(matches!(
                    transport::test_wire::read_request(&mut lifetime).unwrap().operation,
                    Operation::ClientRegister { session_id, daemon_id, session_instance_id }
                        if session_id == expected.session.session_id
                            && daemon_id == expected.session.daemon_id
                            && session_instance_id == expected.session.session_instance_id
                ));
                reply(
                    &mut lifetime,
                    serde_json::json!({
                        "session": expected.session,
                        "client": {"client_id": "channel-client", "token": "fixture-token"}
                    })
                    .into(),
                );
                let read_owned = |stream: &mut UnixStream| {
                    let Operation::Client { authority, request } =
                        transport::test_wire::read_request(stream)
                            .unwrap()
                            .operation
                    else {
                        panic!("notification lookup lost its owner");
                    };
                    assert_eq!(authority.client_id, "channel-client");
                    *request
                };
                let first = ChannelId("channel-1".into());
                for after in [None, Some(first.clone())] {
                    let mut stream = accept();
                    assert!(matches!(read_owned(&mut stream),
                        Operation::Channels {
                            request: ChannelRequest::List { workspace_id, after: requested, .. },
                        } if workspace_id == expected.workspace_id && requested == after
                    ));
                    let (id, next_after) = if after.is_none() {
                        (first.clone(), Some(first.clone()))
                    } else {
                        (expected.channel_id.clone(), None)
                    };
                    reply(
                        &mut stream,
                        Payload::Channels(ChannelResponse::Listed {
                            channels: vec![ChannelSummary {
                                id,
                                workspace_id: expected.workspace_id.clone(),
                                name: "#review".into(),
                                membership: MembershipMode::WorkspaceWide,
                                settings: Default::default(),
                                last_sequence: 8,
                                read_through: 0,
                                unread_attention: true,
                                direct: false,
                                role_thread: None,
                                unread_attention_count: 1,
                            }],
                            next_after,
                        }),
                    );
                }
                let mut stream = accept();
                assert!(matches!(read_owned(&mut stream),
                    Operation::Channels { request: ChannelRequest::Read { channel_id, message_id, .. } }
                        if channel_id == expected.channel_id && message_id == expected.message_id
                ));
                reply(
                    &mut stream,
                    Payload::Channels(ChannelResponse::Message {
                        message: Box::new(ChannelMessage {
                            attachment_spans: Vec::new(),
                            message: MessageSummary {
                                id: expected.message_id,
                                sequence,
                                author: Participant {
                                    id: ParticipantId("agent".into()),
                                    kind: ParticipantKind::Agent,
                                    display_name: "Agent".into(),
                                },
                                posted_at_ms: 1,
                                intent: PostIntent::Question,
                                mentions: Vec::new(),
                                reply_to: None,
                                attachments: Vec::new(),
                                mention_spans: Vec::new(),
                                coordinator_addressee: None,
                                event: None,
                                source: None,
                                role: None,
                            },
                            text: "Ready for review?".into(),
                            attachments: Vec::new(),
                            current_delegation: None,
                            author_harness: None,
                        }),
                    }),
                );
                lifetime
            });
            let client = RegisteredClient::register(&socket).unwrap();
            let session = &mut coordinator.sessions[owner.slot];
            session.identity = Some(client.info().clone());
            let app = session.app.as_mut().unwrap();
            app.socket = client.endpoint().clone();
            app.registry.workspaces.push(Workspace {
                id: target.workspace_id.clone(),
                name: "Owner workspace".into(),
                revision: 1,
                windows: vec![Window {
                    id: "channel-window".into(),
                    name: "Chat".into(),
                    revision: 1,
                    layout: Some(LayoutNode::Chat {
                        pane_id: "channel-chat".into(),
                    }),
                }],
            });
            app.registry.chat_panes.push(ChatPaneInfo {
                id: "channel-chat".into(),
                workspace_id: target.workspace_id.clone(),
                window_id: "channel-window".into(),
            });
            session.owner = Some(Attachment::Local(client));
            coordinator.start_channel_activation(owner, target.clone());
            assert_eq!(coordinator.selected, 0);
            let pending = coordinator.channel_activation.as_ref().unwrap();
            wait_readable(pending.lookup.wake.as_raw_fd());
            let _lifetime = server.join().unwrap();
            if newer_input {
                assert!(
                    !coordinator
                        .route_release(&physical_key(KeyAction::Press), size())
                        .unwrap()
                );
            }
            if replace_generation {
                coordinator.sessions[owner.slot].generation += 1;
            }
            coordinator.complete_channel_activation(size()).unwrap();
            let should_open = sequence == target.sequence && !newer_input && !replace_generation;
            assert_eq!(coordinator.selected, if should_open { 1 } else { 0 });
            assert_eq!(
                coordinator.app().chat.summary().map(|summary| &summary.id),
                should_open.then_some(&target.channel_id),
            );
        }
    }

    #[test]
    fn context_menu_renames_the_clicked_owner_not_the_sidebar_cursor() {
        let (mut coordinator, _captures) = coordinator_fixture();
        let native = SidebarTarget::Workspace("shared-id".into());
        let target = |slot| crate::tree::Target {
            owner: crate::tree::Owner {
                slot,
                generation: 1,
            },
            node: crate::tree::Node::Native(native.clone()),
        };
        for (index, name) in ["Local workspace", "Foreign workspace"]
            .into_iter()
            .enumerate()
        {
            let app = coordinator.sessions[index].app.as_mut().unwrap();
            app.tree = Arc::clone(&coordinator.tree);
            app.registry.revision += 1;
            app.registry.workspaces.push(Workspace {
                id: "shared-id".into(),
                name: name.into(),
                revision: index as u64 + 1,
                windows: Vec::new(),
            });
            app.state.reconcile(&app.registry);
        }
        coordinator.refresh_tree();
        {
            let mut tree = coordinator.tree.lock().unwrap();
            assert!((0..2).all(|slot| {
                tree.rows
                    .iter()
                    .any(|row| row.target.as_ref() == Some(&target(slot)))
            }));
            tree.enter();
            tree.select(target(0));
            assert_eq!(tree.cursor.as_ref(), Some(&target(0)));
        }
        let app = coordinator.app_mut();
        app.synchronize_tree_focus();
        app.open_sidebar_menu(Some(target(1)), (4, 5), size());
        for name in ["ArrowDown", "Enter"] {
            app.key(key(name), &mut io::sink(), size(), &[]).unwrap();
        }
        let Some(SessionAction::Tree {
            target,
            action,
            size,
            preserve_hover,
        }) = app.session_action.take()
        else {
            panic!("rename did not dispatch a tree action");
        };
        coordinator
            .dispatch_tree(target, action, size, preserve_hover)
            .unwrap();

        assert!(
            coordinator.sessions[0]
                .app
                .as_ref()
                .unwrap()
                .state
                .form
                .is_none()
        );
        let form = coordinator.sessions[1]
            .app
            .as_ref()
            .unwrap()
            .state
            .form
            .as_ref()
            .unwrap();
        assert_eq!(form.kind, FormKind::RenameWorkspace);
        assert_eq!(form.fields.primary.value, "Foreign workspace");
        assert_eq!(form.target.as_ref(), Some(&(native, 2)));
    }

    #[test]
    fn in_host_session_switch_keeps_held_key_until_original_hardware_release() {
        let (mut coordinator, [first_input, second_input]) = coordinator_fixture();
        coordinator
            .app_mut()
            .key(key("KeyA"), &mut io::sink(), size(), &[])
            .unwrap();
        assert!(matches!(first_input.try_recv().unwrap(), Operation::Pane {
            request: PaneRequest::Key { event, .. }, ..
        } if event.action == KeyAction::Press));

        coordinator.select(1, size()).unwrap();
        assert!(
            coordinator.sessions[0]
                .app
                .as_ref()
                .unwrap()
                .held
                .contains_key("KeyA")
        );
        assert!(take_operations(&first_input).iter().all(|operation| {
            !matches!(operation, Operation::Pane {
                request: PaneRequest::Key { event, .. }, ..
            } if event.action == KeyAction::Release)
        }));
        assert!(
            coordinator
                .route_release(&physical_key(KeyAction::Repeat), size())
                .unwrap()
        );
        assert!(
            coordinator
                .route_release(&physical_key(KeyAction::Release), size())
                .unwrap()
        );
        assert!(matches!(first_input.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Key { view_id, event },
        } if pane_id == "focused-pane" && view_id == "focused-view"
            && event.key == "KeyA" && event.action == KeyAction::Release));
        assert!(second_input.try_recv().is_err());
    }

    #[test]
    fn physical_focus_loss_releases_inactive_view_and_allows_its_retirement() {
        let (mut coordinator, [first_input, second_input]) = coordinator_fixture();
        coordinator
            .app_mut()
            .key(key("KeyA"), &mut io::sink(), size(), &[])
            .unwrap();
        take_operations(&first_input);
        coordinator.select(1, size()).unwrap();
        take_operations(&first_input);
        coordinator
            .app_mut()
            .key(key("KeyB"), &mut io::sink(), size(), &[])
            .unwrap();
        take_operations(&second_input);
        assert!(
            coordinator.sessions[0].app.as_ref().unwrap().views["focused-pane"]
                .retirement_requested
        );

        assert!(
            !coordinator
                .route_release(&ClientEvent::Reply(b"focus;out".to_vec()), size())
                .unwrap()
        );
        for (capture, expected) in [(&first_input, "KeyA"), (&second_input, "KeyB")] {
            assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
                pane_id, request: PaneRequest::Key { view_id, event },
            } if pane_id == "focused-pane" && view_id == "focused-view"
                && event.key == expected && event.action == KeyAction::Release));
            assert!(capture.try_recv().is_err());
        }
        assert!(
            coordinator
                .sessions
                .iter()
                .all(|session| { session.app.as_ref().unwrap().held.is_empty() })
        );
        assert!(
            coordinator
                .route_release(&physical_key(KeyAction::Repeat), size())
                .unwrap()
        );
        assert!(
            coordinator
                .route_release(&physical_key(KeyAction::Release), size())
                .unwrap()
        );
        assert!(second_input.try_recv().is_err());

        coordinator.tick(size()).unwrap();
        assert!(take_operations(&first_input).iter().any(|operation| {
            matches!(operation, Operation::Pane {
                pane_id, request: PaneRequest::Detach { view_id },
            } if pane_id == "focused-pane" && view_id == "focused-view")
        }));
        coordinator.tick(size()).unwrap();
        let original = coordinator.sessions[0].app.as_ref().unwrap();
        assert!(original.views.is_empty());
        assert!(original.retiring.is_empty());
    }

    #[test]
    fn failed_inactive_cleanup_does_not_prevent_another_sessions_key_release() {
        let (mut coordinator, [first_input, second_input]) = coordinator_fixture();
        coordinator
            .app_mut()
            .key(key("KeyA"), &mut io::sink(), size(), &[])
            .unwrap();
        take_operations(&first_input);
        coordinator.select(1, size()).unwrap();
        take_operations(&first_input);
        coordinator
            .app_mut()
            .key(key("KeyB"), &mut io::sink(), size(), &[])
            .unwrap();
        take_operations(&second_input);
        drop(first_input);
        assert!(
            !coordinator
                .route_release(&ClientEvent::Reply(b"focus;out".to_vec()), size(),)
                .unwrap()
        );
        assert!(coordinator.sessions[0].app.as_ref().unwrap().held["KeyA"].pending);
        assert!(
            coordinator.sessions[1]
                .app
                .as_ref()
                .unwrap()
                .held
                .is_empty()
        );
        assert!(matches!(second_input.try_recv().unwrap(), Operation::Pane {
            request: PaneRequest::Key { event, .. }, ..
        } if event.key == "KeyB" && event.action == KeyAction::Release));
    }

    #[test]
    fn inactive_pending_cleanup_retries_without_admitting_a_foreign_repress() {
        let (mut coordinator, [first_input, second_input]) = coordinator_fixture();
        coordinator
            .app_mut()
            .key(key("KeyA"), &mut io::sink(), size(), &[])
            .unwrap();
        take_operations(&first_input);
        coordinator.select(1, size()).unwrap();
        take_operations(&first_input);
        let original = coordinator.sessions[0].app.as_ref().unwrap();
        let reservations = std::iter::from_fn(|| {
            original
                .input
                .reserve(Operation::Pane {
                    pane_id: "busy".into(),
                    request: PaneRequest::Key {
                        view_id: "busy-view".into(),
                        event: key("KeyB"),
                    },
                })
                .ok()
        })
        .collect::<Vec<_>>();

        coordinator
            .route_release(&ClientEvent::Reply(b"focus;out".to_vec()), size())
            .unwrap();
        assert!(coordinator.sessions[0].app.as_ref().unwrap().held["KeyA"].pending);
        assert!(
            coordinator
                .route_release(&physical_key(KeyAction::Release), size())
                .unwrap()
        );
        assert!(coordinator.sessions[0].app.as_ref().unwrap().held["KeyA"].pending);
        assert_eq!(coordinator.release_owners.get("KeyA"), Some(&(0, 1)));
        assert!(
            coordinator
                .route_release(&physical_key(KeyAction::Press), size())
                .unwrap()
        );
        assert_eq!(coordinator.release_owners.get("KeyA"), Some(&(0, 1)));
        assert!(first_input.try_recv().is_err());
        assert!(second_input.try_recv().is_err());

        drop(reservations);
        coordinator.tick(size()).unwrap();
        let operations = take_operations(&first_input);
        assert!(matches!(&operations[0], Operation::Pane {
            request: PaneRequest::Key { view_id, event }, ..
        } if view_id == "focused-view" && event.key == "KeyA"
            && event.action == KeyAction::Release));
        assert!(
            coordinator.sessions[0]
                .app
                .as_ref()
                .unwrap()
                .held
                .is_empty()
        );
        assert!(
            !coordinator
                .route_release(&physical_key(KeyAction::Press), size())
                .unwrap()
        );
        assert!(!coordinator.release_owners.contains_key("KeyA"));
        coordinator
            .app_mut()
            .key(key("KeyA"), &mut io::sink(), size(), &[])
            .unwrap();
        assert!(matches!(second_input.try_recv().unwrap(), Operation::Pane {
            request: PaneRequest::Key { event, .. }, ..
        } if event.key == "KeyA" && event.action == KeyAction::Press));
    }

    #[test]
    fn focus_loss_preserves_inactive_paste_barrier_and_accepted_key_suffix() {
        let (mut coordinator, [first_input, second_input]) = coordinator_fixture();
        let app = coordinator.app_mut();
        app.key(key("KeyA"), &mut io::sink(), size(), &[]).unwrap();
        take_operations(&first_input);
        coordinator
            .route_device_reply(b"5522;type=read:status=OK:pw=cHc=;", &mut io::sink())
            .unwrap();
        coordinator
            .app_mut()
            .key(key("KeyB"), &mut io::sink(), size(), &[])
            .unwrap();
        assert!(first_input.try_recv().is_err());
        coordinator.select(1, size()).unwrap();
        take_operations(&first_input);
        coordinator
            .route_release(&ClientEvent::Reply(b"focus;out".to_vec()), size())
            .unwrap();
        coordinator.tick(size()).unwrap();
        assert!(first_input.try_recv().is_err());
        assert!(
            coordinator.sessions[0]
                .app
                .as_ref()
                .unwrap()
                .held
                .values()
                .all(|held| held.pending)
        );

        assert!(
            coordinator
                .route_device_reply(b"5522;type=read:status=DONE:pw=cHc=;", &mut io::sink())
                .unwrap()
        );
        assert!(matches!(first_input.try_recv().unwrap(), Operation::Pane {
            request: PaneRequest::Key { event, .. }, ..
        } if event.key == "KeyB" && event.action == KeyAction::Press));
        assert!(first_input.try_recv().is_err());
        coordinator.tick(size()).unwrap();
        let released = take_operations(&first_input)
            .into_iter()
            .filter_map(|operation| match operation {
                Operation::Pane {
                    pane_id,
                    request: PaneRequest::Key { view_id, event },
                } => {
                    assert_eq!(pane_id, "focused-pane");
                    assert_eq!(view_id, "focused-view");
                    assert!(event.action == KeyAction::Release);
                    Some(event.key)
                }
                _ => None,
            })
            .collect::<HashSet<_>>();
        assert_eq!(released, HashSet::from(["KeyA".into(), "KeyB".into()]));
        assert!(second_input.try_recv().is_err());
    }

    #[test]
    fn removed_and_replaced_generations_consume_old_repeat_and_release_tombstones() {
        let (mut coordinator, [first_input, second_input]) = coordinator_fixture();
        for name in ["KeyA", "KeyB"] {
            coordinator
                .app_mut()
                .key(key(name), &mut io::sink(), size(), &[])
                .unwrap();
        }
        take_operations(&first_input);
        coordinator.remove(0, size(), false).unwrap();
        assert_eq!(coordinator.selected, 1);
        assert!(
            coordinator
                .route_release(&physical_key(KeyAction::Repeat), size())
                .unwrap()
        );
        assert!(
            coordinator
                .route_release(&physical_key(KeyAction::Release), size())
                .unwrap()
        );
        assert!(!coordinator.release_owners.contains_key("KeyA"));
        assert!(second_input.try_recv().is_err());

        let (mut replacement, replacement_input) = fixture();
        attach_fixture(&mut replacement);
        let session = &mut coordinator.sessions[0];
        session.present = true;
        session.generation += 1;
        session.app = Some(replacement);
        session.registry = Some(Pump::capture());
        coordinator.select(0, size()).unwrap();
        assert!(
            coordinator
                .route_release(&ClientEvent::Reply(b"key;98;1:2".to_vec()), size())
                .unwrap()
        );
        assert!(
            coordinator
                .route_release(&ClientEvent::Reply(b"key;98;1:3".to_vec()), size())
                .unwrap()
        );
        assert!(!coordinator.release_owners.contains_key("KeyB"));
        assert!(replacement_input.try_recv().is_err());
        assert!(
            !coordinator
                .route_release(&physical_key(KeyAction::Press), size())
                .unwrap()
        );
        coordinator
            .app_mut()
            .key(key("KeyA"), &mut io::sink(), size(), &[])
            .unwrap();
        assert!(
            matches!(replacement_input.try_recv().unwrap(), Operation::Pane {
            request: PaneRequest::Key { event, .. }, ..
        } if event.key == "KeyA" && event.action == KeyAction::Press)
        );
    }

    #[test]
    fn queued_remote_attempts_cannot_consume_the_local_admission_reserve() {
        assert!(!admission_available(6, 6, true));
        assert!(admission_available(6, 6, false));
        assert!(!admission_available(8, 6, false));
        assert!(admission_available(5, 5, true));
    }

    #[test]
    fn retries_are_bounded_and_never_busy() {
        assert_eq!(retry_delay(1), Duration::from_millis(500));
        assert_eq!(retry_delay(2), Duration::from_secs(1));
        assert_eq!(retry_delay(u32::MAX), Duration::from_secs(30));
        assert!((1..=100).all(|n| retry_delay(n) >= Duration::from_millis(500)));
    }

    #[test]
    fn logical_session_binding_rejects_replacement_but_accepts_new_incarnation() {
        let first = SessionInfo {
            name: "work".into(),
            session_id: "logical".into(),
            daemon_id: "old".into(),
            session_instance_id: "old-instance".into(),
        };
        let mut candidate = first.clone();
        candidate.session_instance_id = "new-instance".into();
        assert!(validate_identity(Some(&first.session_id), &candidate, std::iter::empty()).is_ok());
        candidate.daemon_id = "new".into();
        assert!(validate_identity(Some(&first.session_id), &candidate, std::iter::empty()).is_ok());
        candidate.session_id = "replacement".into();
        assert!(
            validate_identity(Some(&first.session_id), &candidate, std::iter::empty()).is_err()
        );
    }

    #[test]
    fn aliases_require_the_same_daemon_owner_not_a_name_or_logical_uuid() {
        let first = SessionInfo {
            name: "work".into(),
            session_id: "logical".into(),
            daemon_id: "one".into(),
            session_instance_id: "instance".into(),
        };
        let mut candidate = first.clone();
        candidate.daemon_id = "two".into();
        assert!(validate_identity(None, &candidate, std::iter::once(&first)).is_ok());
        candidate.daemon_id.clone_from(&first.daemon_id);
        candidate.name = "alias".into();
        assert!(validate_identity(None, &candidate, std::iter::once(&first)).is_err());
        candidate.session_instance_id = "reopened-instance".into();
        assert!(validate_identity(None, &candidate, std::iter::once(&first)).is_ok());
        candidate
            .session_instance_id
            .clone_from(&first.session_instance_id);
        candidate.session_id = "another-session-on-same-host".into();
        assert!(validate_identity(None, &candidate, std::iter::once(&first)).is_ok());
    }

    fn pending_session(now: Instant) -> Session {
        Session::new(
            SessionTarget::Remote(crate::remote::RemoteTarget {
                destination: "example.invalid".into(),
                session_name: "work".into(),
                helper: None,
                ssh_config: None,
                forward_agent: false,
                detach_others: true,
            }),
            now,
        )
    }

    #[test]
    fn only_initial_tui_admission_sends_remote_bootstrap_geometry() {
        use crate::remote::{RemoteSession, RemoteSessionMissing, RemoteTarget};
        use std::{fs, os::unix::fs::PermissionsExt, process::Command};

        const PROBE: &str = "BKPR_REMOTE_BOOTSTRAP_PROBE";
        const HELP: &str = "remote helper";
        if let Some(directory) = std::env::var_os(PROBE).map(PathBuf::from) {
            let target = RemoteTarget {
                destination: "fixture".into(),
                session_name: "test session".into(),
                helper: Some(directory.join(HELP)),
                ssh_config: None,
                forward_agent: false,
                detach_others: false,
            };
            let initial = Size {
                cols: 157,
                rows: 49,
                cell_width: 9,
                cell_height: 23,
            };
            let new_coordinator = |geometry| {
                Coordinator::new(
                    vec![SessionTarget::Remote(target.clone())],
                    Options {
                        read_only: true,
                        ..Options::default()
                    },
                    geometry,
                )
                .unwrap()
            };
            let await_failure = |coordinator: &mut Coordinator, geometry| {
                let mut ready = libc::pollfd {
                    fd: coordinator.connections.as_ref().unwrap().wake.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                assert_eq!(unsafe { libc::poll(&mut ready, 1, 5_000) }, 1);
                coordinator.tick(geometry).unwrap();
                assert!(coordinator.sessions[0].phase == Phase::Offline);
            };
            let mut coordinator = new_coordinator(initial);
            coordinator.tick(initial).unwrap();
            coordinator.tick(initial).unwrap();
            await_failure(&mut coordinator, initial);
            assert!(coordinator.sessions[0].next_attempt.is_none());

            coordinator
                .dispatch_tree(
                    crate::tree::Target {
                        owner: coordinator.current_owner(),
                        node: crate::tree::Node::Session,
                    },
                    crate::keyguide::Action::ReconnectSession,
                    size(),
                    false,
                )
                .unwrap();
            coordinator.tick(size()).unwrap();
            await_failure(&mut coordinator, size());
            assert!(coordinator.sessions[0].next_attempt.is_none());
            drop(coordinator);

            let large = Size {
                cols: 720,
                rows: 400,
                ..initial
            };
            let mut coordinator = new_coordinator(large);
            coordinator.tick(large).unwrap();
            coordinator.tick(large).unwrap();
            await_failure(&mut coordinator, large);
            assert!(coordinator.sessions[0].next_attempt.is_none());

            // Model a lost established attachment with a due retry, without
            // calling force reconnect (which also clears bootstrap permission).
            let session = &mut coordinator.sessions[0];
            session.ever_active = true;
            let now = Instant::now();
            let delay = retry_delay(session.failures + 1);
            session.record_failure(&anyhow::anyhow!("transport lost"), now - delay);
            assert_eq!(session.next_attempt, Some(now));
            coordinator.tick(large).unwrap();
            assert!(coordinator.sessions[0].phase == Phase::Connecting);
            await_failure(&mut coordinator, large);
            assert!(coordinator.sessions[0].next_attempt.is_some());
            assert!(
                RemoteSession::inspect(target.clone())
                    .unwrap_err()
                    .is::<RemoteSessionMissing>()
            );
            assert!(
                RemoteSession::connect(target)
                    .err()
                    .unwrap()
                    .is::<RemoteSessionMissing>()
            );
            println!("{PROBE}");
            return;
        }

        // Only the child test sees the fixture's PATH. Run the exact helper
        // command through a shell, like SSH, and record its actual argv.
        let directory = tempfile::tempdir().unwrap();
        let ssh = directory.path().join("ssh");
        fs::write(
            &ssh,
            b"#!/bin/sh\nfor command do :; done\nexec /bin/sh -c \"$command\"\n",
        )
        .unwrap();
        let helper = directory.path().join(HELP);
        fs::write(
            &helper,
            b"#!/bin/sh\n\
              [ -z \"${BKPR_REMOTE_BOOTSTRAP_PROBE+x}\" ] || exit 99\n\
              printf '%s\\0' \"$@\" >> \"$0.argv\"\n\
              printf 'Error: session runtime directory is absent\\n' >&2\n\
              exit 1\n",
        )
        .unwrap();
        for executable in [&ssh, &helper] {
            fs::set_permissions(executable, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::sessions::tests::only_initial_tui_admission_sends_remote_bootstrap_geometry",
                "--nocapture",
            ])
            .env("PATH", directory.path())
            .env(PROBE, directory.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains(PROBE),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let recorded = fs::read_to_string(helper.with_extension("argv")).unwrap();
        let args: Vec<_> = recorded.split_terminator('\0').collect();
        assert_eq!(
            args,
            [
                "__remote-helper",
                "--stdio",
                "--open-session",
                "157",
                "49",
                "9",
                "23",
                "__remote-helper",
                "--stdio",
                "__remote-helper",
                "--stdio",
                "--open-session",
                "500",
                "300",
                "9",
                "23",
                "__remote-helper",
                "--stdio",
                "__remote-helper",
                "--stdio",
                "__remote-helper",
                "--stdio",
            ]
        );
    }

    #[test]
    fn projection_keeps_literal_remote_fields_separate_and_uses_admitted_name() {
        let mut session = pending_session(Instant::now());
        let SessionTarget::Remote(target) = &mut session.target else {
            unreachable!();
        };
        target.destination = "user@[2001:db8::1]".into();
        target.session_name = "literal/session:name".into();
        let empty = EmptyMetadata::new();
        assert!(refresh_presentation(0, &mut session, &empty));
        let group = &session.presentation.as_ref().unwrap().group;
        assert_eq!(group.name, "literal/session:name");
        assert_eq!(group.host.as_deref(), Some("user@[2001:db8::1]"));

        session.identity = Some(SessionInfo {
            name: "authoritative session".into(),
            session_id: "logical".into(),
            daemon_id: "daemon".into(),
            session_instance_id: "instance".into(),
        });
        assert!(refresh_presentation(0, &mut session, &empty));
        assert_eq!(
            session.presentation.as_ref().unwrap().group.name,
            "authoritative session"
        );
        session.generation += 1;
        session.phase = Phase::Offline;
        assert!(refresh_presentation(0, &mut session, &empty));
        let group = &session.presentation.as_ref().unwrap().group;
        assert_eq!(group.name, "authoritative session");
        assert_eq!(group.host.as_deref(), Some("user@[2001:db8::1]"));
    }

    #[test]
    fn suspended_view_metadata_is_excluded_until_live_again() {
        let (mut app, _) = fixture();
        attach_fixture(&mut app);
        let mut session = pending_session(Instant::now());
        session.generation = 1;
        session.phase = Phase::Online;
        session.app = Some(app);
        let empty = EmptyMetadata::new();
        assert!(refresh_presentation(0, &mut session, &empty));
        assert!(
            session
                .presentation
                .as_ref()
                .unwrap()
                .snapshots
                .contains_key("focused-pane")
        );
        session
            .app
            .as_mut()
            .unwrap()
            .views
            .get_mut("focused-pane")
            .unwrap()
            .restore = RestorePhase::Suspended;
        assert!(refresh_presentation(0, &mut session, &empty));
        assert!(
            !session
                .presentation
                .as_ref()
                .unwrap()
                .snapshots
                .contains_key("focused-pane")
        );
        session
            .app
            .as_mut()
            .unwrap()
            .views
            .get_mut("focused-pane")
            .unwrap()
            .restore = RestorePhase::Active;
        assert!(refresh_presentation(0, &mut session, &empty));
        assert!(
            session
                .presentation
                .as_ref()
                .unwrap()
                .snapshots
                .contains_key("focused-pane")
        );
    }

    #[test]
    fn failed_initial_activation_is_manual_even_after_one_shot_admission_was_consumed() {
        let now = Instant::now();
        let mut session = pending_session(now);
        session.initial_activation = false;
        session.phase = Phase::Activating;
        session.cancellation.cancel();
        session.record_failure(&anyhow::anyhow!("helper is missing"), now);
        assert!(session.phase == Phase::Offline);
        assert!(session.next_attempt.is_none());
        assert!(session.status.contains("Press R"));
        assert!(session.present);
    }

    #[test]
    fn missing_remote_session_explains_how_to_recover_without_transport_noise() {
        let now = Instant::now();
        let mut session = pending_session(now);
        let error = anyhow::anyhow!("reading remote control header: early eof")
            .context(crate::remote::RemoteSessionMissing);
        session.record_failure(&error, now);
        assert!(
            session
                .status
                .contains("Check the name or start the session")
        );
        assert!(session.status.contains("Press R in Sessions to retry"));
        assert!(!session.status.contains("early eof"));
    }

    #[test]
    fn ssh_family_recovery_distinguishes_refusal_from_an_uncertain_open() {
        use crate::remote::RemoteIncompatibleBuild;
        let now = Instant::now();
        let mut session = pending_session(now);
        let refused = RemoteIncompatibleBuild::Refused {
            client_family: 11,
            helper_family: std::num::NonZeroU32::new(12).unwrap(),
        };
        assert_ne!(
            session.record_failure(&refused.into(), now),
            diagnostics::Outcome::Unknown
        );
        assert!(session.status.contains("reconnect to an existing session"));
        assert!(
            session
                .status
                .contains("Rerun the original command to open a new session.")
        );
        let hint = RemoteIncompatibleBuild::LegacyHint { client_family: 12 };
        let lost = crate::transport::mark_outcome_unknown(hint.into());
        assert_eq!(
            session.record_failure(&lost, now),
            diagnostics::Outcome::Unknown
        );
        assert!(session.status.contains("helper version unknown"));
        assert!(
            session
                .status
                .contains("The last operation may already have happened.")
        );
        assert!(
            session
                .status
                .contains("Check whether the session was created")
        );
        assert!(!session.status.contains("Rerun the original command"));
        assert!(session.next_attempt.is_none());
    }

    #[test]
    fn offline_details_follow_the_displayed_session_and_preserve_unknown_activation() {
        let now = Instant::now();
        let (app, _) = fixture();
        let targets = ["alpha", "beta"].map(|name| {
            let mut session = pending_session(now);
            let SessionTarget::Remote(target) = &mut session.target else {
                unreachable!();
            };
            target.session_name = name.into();
            session.target
        });
        let mut coordinator =
            Coordinator::new(targets.into(), app.options.clone(), size()).unwrap();
        coordinator
            .fail(
                0,
                transport::mark_outcome_unknown(anyhow::anyhow!("alpha activation reply lost")),
            )
            .unwrap();
        coordinator
            .fail(1, anyhow::anyhow!("beta refused"))
            .unwrap();

        for (index, text, outcome) in [
            (
                0,
                "alpha activation reply lost",
                diagnostics::Outcome::Unknown,
            ),
            (1, "beta refused", diagnostics::Outcome::NotApplicable),
        ] {
            coordinator.select(index, size()).unwrap();
            coordinator.tick(size()).unwrap();
            let id = coordinator.app().latest_diagnostic().unwrap();
            let store = coordinator.diagnostics.lock().unwrap();
            let incident = store.get(id).unwrap();
            assert_eq!(incident.outcome, outcome);
            assert!(incident.details.contains(text));
        }
        assert!(
            coordinator.sessions[0]
                .status
                .contains("may already have happened")
        );
    }

    #[test]
    fn established_loss_retries_but_replacement_rejection_stays_pinned_and_manual() {
        let now = Instant::now();
        let mut session = pending_session(now);
        session.expected_session = Some("pinned".into());
        session.ever_active = true;
        session.record_failure(&anyhow::anyhow!("transport lost"), now);
        assert_eq!(session.next_attempt, Some(now + Duration::from_millis(500)));
        session.record_failure(&IdentityRejection::Replacement.into(), now);
        assert!(session.phase == Phase::Rejected);
        assert!(session.next_attempt.is_none());
        assert_eq!(session.expected_session.as_deref(), Some("pinned"));
        assert!(session.present);
    }

    #[test]
    fn force_reconnect_invalidates_old_generation_before_admission_without_resetting_policy() {
        let now = Instant::now();
        let mut session = pending_session(now);
        session.generation = 8;
        session.initial_activation = false;
        session.expected_session = Some("pinned".into());
        session.record_failure(&anyhow::anyhow!("old failure"), now);
        let old = session.cancellation.clone();
        session.queue_reconnect(now).unwrap();
        assert!(old.is_cancelled());
        assert_eq!(session.generation, 9);
        assert!(!session.cancellation.is_cancelled());
        assert!(session.phase == Phase::Queued);
        assert_eq!(session.next_attempt, Some(now));
        assert!(!session.initial_activation);
        assert!(!session.ever_active);
        assert_eq!(session.expected_session.as_deref(), Some("pinned"));
    }

    #[test]
    fn initial_empty_headless_is_not_a_last_close_transition() {
        let mut membership = Membership::default();
        let mut registry = empty_registry();
        assert!(!membership.observe(&registry));
        registry.revision += 1;
        assert!(!membership.observe(&registry));
        registry.workspaces.push(Workspace {
            id: "workspace".into(),
            name: "workspace".into(),
            revision: 1,
            windows: vec![Window {
                id: "window".into(),
                name: "window".into(),
                revision: 1,
                layout: None,
            }],
        });
        assert!(!membership.observe(&registry));
        registry.workspaces[0].windows.clear();
        assert!(membership.observe(&registry));
        assert!(!membership.observe(&registry));
        registry.workspaces.clear();
        assert!(membership.observe(&registry));
    }

    #[test]
    fn retained_execution_metadata_alone_never_declares_semantic_session_end() {
        let mut membership = Membership::default();
        let mut registry = empty_registry();
        registry.panes.push(PaneInfo {
            id: "pane".into(),
            workspace_id: None,
            window_id: None,
            title: String::new(),
            status: PaneStatus::Exited,
            exit_code: Some(0),
            cwd: PathBuf::new(),
            foreground_cwd: None,
            harness: None,
            harness_status: None,
            project: None,
            home: PathBuf::new(),
            isolated_environment: false,
            harness_status_changed_at_ms: None,
        });
        assert!(!membership.observe(&registry));
        registry.panes[0].status = PaneStatus::Stopped;
        assert!(!membership.observe(&registry));
        registry.panes[0].status = PaneStatus::Running;
        assert!(!membership.observe(&registry));
        registry.panes[0].status = PaneStatus::Exited;
        assert!(!membership.observe(&registry));
        registry.panes.clear();
        assert!(membership.observe(&registry));
    }

    #[test]
    fn clipboard_reply_ids_bind_attachment_and_attempt_without_parsing_native_ids() {
        assert_eq!(physical_origin("a2g17_native_g9_other"), Some((1, 17)));
        assert_eq!(physical_origin("a0g17_native"), None);
        assert_eq!(physical_origin("native-backend-id"), None);
        assert_eq!(physical_origin("a2gwrong_native"), None);
    }

    fn stop_target(
        coordinator: &mut Coordinator,
        index: usize,
    ) -> crate::controller::SessionStopTarget {
        let target = crate::controller::SessionStopTarget {
            owner: crate::tree::Owner {
                slot: index,
                generation: coordinator.sessions[index].generation,
            },
            session: SessionInfo {
                name: format!("session-{index}"),
                session_id: format!("logical-{index}"),
                daemon_id: "host".into(),
                session_instance_id: format!("runtime-{index}"),
            },
            host: Some("fixture-host".into()),
        };
        coordinator.sessions[index].identity = Some(target.session.clone());
        target
    }

    #[test]
    fn changed_generation_and_read_only_transition_reject_confirmed_inactive_stop() {
        let (mut coordinator, captures) = coordinator_fixture();
        let target = stop_target(&mut coordinator, 1);
        coordinator
            .app_mut()
            .open_form(FormKind::StopSession(target.clone()), String::new())
            .unwrap();
        coordinator.app_mut().state.form.as_mut().unwrap().confirmed = true;
        coordinator.sessions[1].generation += 1;
        assert!(coordinator.submit_stop(target.clone()).is_err());
        coordinator.sessions[1].generation = target.owner.generation;
        coordinator.options.read_only = true;
        assert!(coordinator.submit_stop(target).is_err());
        assert_eq!(coordinator.selected, 0);
        assert!(coordinator.stops.is_empty());
        assert!(captures.iter().all(|capture| capture.try_recv().is_err()));
    }

    #[test]
    fn unknown_session_stop_remains_unknown_dismissible_and_never_auto_reconnects() {
        let (mut coordinator, _) = coordinator_fixture();
        let target = stop_target(&mut coordinator, 1);
        coordinator
            .app_mut()
            .open_form(FormKind::StopSession(target.clone()), String::new())
            .unwrap();
        coordinator.app_mut().state.form.as_mut().unwrap().pending = Some(target.key());
        let origin = coordinator.current_owner();
        coordinator.sessions[1].stop = StopState::Pending;
        coordinator.sessions[1].ever_active = true;
        coordinator.stops.insert(
            target.key(),
            PendingStop {
                target: target.clone(),
                origin,
            },
        );
        coordinator
            .complete_stop(
                jobs::Completion {
                    key: target.key(),
                    result: Ok(Background::SessionStop(Err(
                        transport::mark_outcome_unknown(anyhow::anyhow!("lost original receipt")),
                    ))),
                },
                size(),
            )
            .unwrap();
        assert!(coordinator.app().state.form.as_ref().unwrap().ambiguous);
        assert!(coordinator.submit_stop(target).is_err());
        coordinator.app_mut().cancel_modal();
        assert!(coordinator.app().state.form.is_none());
        let session = &mut coordinator.sessions[1];
        session.record_failure(&anyhow::anyhow!("transport closed"), Instant::now());
        assert!(session.next_attempt.is_none());
        assert_eq!(session.stop, StopState::Finished);
        session.queue_reconnect(Instant::now()).unwrap();
        assert!(session.next_attempt.is_some());
        assert_eq!(session.stop, StopState::None);
    }

    #[test]
    fn last_session_exit_waits_for_stop_receipt_and_retains_failed_cleanup() {
        let (mut coordinator, _) = coordinator_fixture();
        let target = stop_target(&mut coordinator, 1);
        for session in &mut coordinator.sessions {
            session.present = false;
        }
        let origin = coordinator.current_owner();
        coordinator.stops.insert(
            target.key(),
            PendingStop {
                target: target.clone(),
                origin,
            },
        );
        assert!(!coordinator.should_exit());
        coordinator
            .complete_stop(
                jobs::Completion {
                    key: target.key(),
                    result: Ok(Background::SessionStop(Err(anyhow::anyhow!(
                        "durable cleanup rejected"
                    )))),
                },
                size(),
            )
            .unwrap();
        assert!(coordinator.should_exit());
        assert!(
            format!("{:#}", coordinator.stop_error.as_ref().unwrap())
                .contains("durable cleanup rejected")
        );
    }
}
