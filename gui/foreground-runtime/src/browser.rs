//! Foreground-only navigation of authenticated SSH endpoints.

mod chat;
mod clipboard;
mod home;
mod links;
mod prompts;
mod push;
mod reconnect;
mod usage;
use super::{
    AuthorityChanged, EndpointRequest, ForegroundRuntime, PaneCatalog, PaneInput, PaneRequest,
    SessionEntry, SessionRefused,
};
use anyhow::Result;
use bkpr_foreground_transport::{
    CreationOutcome, SessionInfo, Size, UsageThresholds, create_shell,
};
use bkpr_mobile_preview::{
    CatalogOverview, CatalogRoute, CatalogSessions, ConnectedRemote, ForegroundPane, Harness,
    OutgoingPage, PaneFixture, PaneState, ProjectAccent, ProjectFixture, RemoteHost,
    SessionFixture, SessionSummary, UsageProjection, WorkspaceFixture,
};
use chat::{Chat, Composer, ResumeChat, RetainedChat};
use reconnect::Connections;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    rc::Rc,
    sync::Arc,
};

pub use chat::AttachmentExportObserver;

type ExternalLinkHandler = Rc<dyn Fn(&str) -> anyhow::Result<()>>;
pub use push::{PushChallenge, PushDistributor, PushPlatform, PushTap};

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Home,
    Manage,
    Settings,
    FindingPanes,
    Workspaces,
    LoadingChannels,
    History,
    Watching,
    PausedPane,
}

enum Refresh {
    Sessions(VecDeque<SharedString>),
    Workspaces,
}

const RETAINED_SESSIONS: usize = 4;
const CREATION_UNKNOWN: &str =
    "Creation unconfirmed. Reopen this session to check before trying again.";

struct WorkspaceVisit {
    panes: Arc<PaneCatalog>,
    overview: CatalogOverview,
    expanded: ModelRc<bool>,
    scroll: f32,
    usage: Option<Rc<RefCell<UsageProjection>>>,
    usage_expanded: bool,
}

impl WorkspaceVisit {
    fn new(panes: PaneCatalog, previous: Option<&Self>) -> Self {
        let expanded = match previous {
            Some(previous) => previous.expansion_for(&panes),
            None => rows(std::iter::repeat_n(false, panes.workspaces.len())),
        };
        let previous_usage = previous.filter(|visit| visit.panes.session == panes.session);
        let usage = previous_usage.and_then(|visit| visit.usage.clone());
        let usage_expanded = previous_usage.is_some_and(|visit| visit.usage_expanded);
        Self {
            overview: workspace_cards(&panes),
            panes: Arc::new(panes),
            expanded,
            scroll: previous.map_or(0.0, |visit| visit.scroll),
            usage,
            usage_expanded,
        }
    }

    fn expansion_for(&self, panes: &PaneCatalog) -> ModelRc<bool> {
        if self
            .panes
            .workspaces
            .iter()
            .map(|workspace| &workspace.workspace_id)
            .eq(panes
                .workspaces
                .iter()
                .map(|workspace| &workspace.workspace_id))
        {
            return self.expanded.clone();
        }
        let expanded: HashSet<_> = self
            .panes
            .workspaces
            .iter()
            .zip(self.expanded.iter())
            .filter_map(|(workspace, expanded)| expanded.then_some(&workspace.workspace_id))
            .collect();
        rows(
            panes
                .workspaces
                .iter()
                .map(|w| expanded.contains(&w.workspace_id)),
        )
    }

    fn workspace_index(&self, id: &str) -> Option<usize> {
        self.panes
            .workspaces
            .iter()
            .position(|workspace| workspace.workspace_id == id)
    }
}

fn matches_session(panes: &PaneCatalog, entry: &SessionEntry) -> bool {
    entry.running
        && entry.session_id == panes.session.session_id
        && entry.daemon_id.as_deref() == Some(panes.session.daemon_id.as_str())
        && entry.name == panes.session.name
}

struct Catalog {
    row: ConnectedRemote,
    endpoint: Arc<EndpointRequest>,
    notification_only: bool,
    sessions: Vec<SessionEntry>,
    visits: VecDeque<WorkspaceVisit>,
    panes: Option<Arc<PaneCatalog>>,
    workspace: Option<usize>,
    chat: Chat,
    retained_chat: Option<RetainedChat>,
    composer: Composer,
    unconfirmed_creations: Vec<SessionInfo>,
}

impl Drop for Catalog {
    fn drop(&mut self) {
        self.endpoint.identity.retire_password_visit();
    }
}

impl Catalog {
    fn new(
        id: SharedString,
        endpoint: Arc<EndpointRequest>,
        sessions: Vec<SessionEntry>,
        picks: &[String],
    ) -> Self {
        let (attachment_flags, shown) = session_picks(&sessions, picks);
        let row = ConnectedRemote {
            id,
            sessions: session_cards(&endpoint, &sessions),
            attachment_flags,
            shown,
            summaries: rows(std::iter::repeat_n(
                SessionSummary::default(),
                sessions.len(),
            )),
        };
        Self {
            row,
            endpoint,
            notification_only: false,
            sessions,
            visits: VecDeque::new(),
            panes: None,
            workspace: None,
            chat: Chat::default(),
            retained_chat: None,
            composer: Composer::default(),
            unconfirmed_creations: Vec::new(),
        }
    }

    fn session_index(&self, id: &str) -> Option<usize> {
        self.sessions
            .iter()
            .position(|session| session.running && session.session_id == id)
    }

    fn attached_session(&self, id: &str) -> Option<&SessionEntry> {
        let index = self.session_index(id)?;
        (self.row.attachment_flags.row_data(index) == Some(true)).then(|| &self.sessions[index])
    }

    fn apply_picks(&mut self, picks: &[String]) {
        for index in 0..self.sessions.len() {
            let session = &self.sessions[index];
            let shown = session.running && picks.contains(&session.session_id);
            self.set_attached(index, shown);
        }
    }

    fn set_attached(&mut self, index: usize, shown: bool) {
        if self.row.attachment_flags.row_data(index) == Some(shown) {
            return;
        }
        let attached = &self.row.shown;
        if shown {
            attached
                .insert_row(attached.row_count(), index as i32)
                .expect("catalog session model supports insertion");
        } else {
            let row = attached
                .iter()
                .position(|row| row == index as i32)
                .expect("attached catalog session has a row");
            attached
                .remove_row(row)
                .expect("catalog session model supports removal");
            let id = &self.sessions[index].session_id;
            if let Some(visit) = self.visit_index(id) {
                self.visits.remove(visit);
            }
            self.row
                .summaries
                .set_row_data(index, SessionSummary::default());
            if self
                .panes
                .as_ref()
                .is_some_and(|p| p.session.session_id == *id)
            {
                self.select_panes(None);
            }
        }
        self.row.attachment_flags.set_row_data(index, shown);
    }

    fn apply_sessions(&mut self, sessions: Vec<SessionEntry>, picks: &[String]) -> bool {
        if self.sessions == sessions {
            return false;
        }
        let indices: HashMap<_, _> = sessions
            .iter()
            .enumerate()
            .map(|(index, session)| (session.session_id.as_str(), index))
            .collect();
        self.composer.reconcile_sessions(|session, daemon| {
            indices
                .get(session)
                .is_some_and(|&index| sessions[index].daemon_id.as_deref() == Some(daemon))
        });
        self.unconfirmed_creations.retain(|session| {
            indices
                .get(session.session_id.as_str())
                .is_some_and(|&index| {
                    let entry = &sessions[index];
                    entry.running
                        && entry.name == session.name
                        && entry.daemon_id.as_deref() == Some(session.daemon_id.as_str())
                })
        });
        let (attachment_flags, shown) = session_picks(&sessions, picks);
        let still_known = |panes: &PaneCatalog| {
            indices
                .get(panes.session.session_id.as_str())
                .is_some_and(|&index| matches_session(panes, &sessions[index]))
        };
        self.visits.retain(|visit| still_known(&visit.panes));
        if self.panes.as_ref().is_some_and(|panes| !still_known(panes)) {
            self.select_panes(None);
        }
        let mut summaries = vec![SessionSummary::default(); sessions.len()];
        for (old_index, old) in self.sessions.iter().enumerate() {
            if let Some(&index) = indices.get(old.session_id.as_str())
                && sessions[index] == *old
                && attachment_flags.row_data(index) == Some(true)
                && let Some(summary) = self.row.summaries.row_data(old_index)
            {
                summaries[index] = summary;
            }
        }
        self.row.sessions = session_cards(&self.endpoint, &sessions);
        self.row.attachment_flags = attachment_flags;
        self.row.summaries = ModelRc::new(VecModel::from(summaries));
        self.row.shown = shown;
        self.sessions = sessions;
        true
    }

    fn visit_index(&self, id: &str) -> Option<usize> {
        self.visits
            .iter()
            .position(|visit| visit.panes.session.session_id == id)
    }

    fn cache_workspaces(&mut self, panes: PaneCatalog) -> bool {
        self.remember_summary(&panes);
        let previous = self.visit_index(&panes.session.session_id);
        if previous.is_some_and(|index| *self.visits[index].panes == panes) {
            return false;
        }
        let previous = previous.and_then(|index| self.visits.remove(index));
        let visit = WorkspaceVisit::new(panes, previous.as_ref());
        if self.visits.len() == RETAINED_SESSIONS {
            self.visits.pop_back();
        }
        self.visits.push_front(visit);
        true
    }

    fn select_panes(&mut self, panes: Option<Arc<PaneCatalog>>) {
        if self.panes.as_ref().map(|previous| &previous.session)
            != panes.as_ref().map(|new| &new.session)
            || self.retained_chat.as_ref().is_some_and(|chat| {
                panes.as_ref().is_none_or(|panes| {
                    !panes
                        .workspaces
                        .iter()
                        .any(|workspace| workspace.workspace_id == chat.workspace())
                })
            })
        {
            self.retained_chat = None;
        }
        if let Some(panes) = panes.as_deref() {
            self.composer.reconcile_workspaces(panes);
        }
        self.panes = panes;
        self.workspace = None;
        self.chat = Chat::default();
    }
}

#[derive(Default)]
struct Remotes {
    connected: Vec<Catalog>,
    selected: Option<SharedString>,
}

impl Remotes {
    fn index(&self, id: &str) -> Option<usize> {
        self.connected
            .iter()
            .position(|catalog| catalog.row.id == id)
    }

    fn get(&self, id: &str) -> Option<&Catalog> {
        self.index(id).map(|index| &self.connected[index])
    }

    fn get_mut(&mut self, id: &str) -> Option<&mut Catalog> {
        self.index(id).map(|index| &mut self.connected[index])
    }

    fn selected(&self) -> Option<&Catalog> {
        self.get(self.selected.as_deref()?)
    }

    fn selected_mut(&mut self) -> Option<&mut Catalog> {
        let index = self.index(self.selected.as_deref()?)?;
        Some(&mut self.connected[index])
    }

    fn remove(&mut self, id: &str) -> bool {
        let Some(index) = self.index(id) else {
            return false;
        };
        self.connected.remove(index);
        if self.selected.as_deref() == Some(id) {
            self.selected = None;
        }
        true
    }
}

struct Breadcrumbs {
    session: SharedString,
    workspace: SharedString,
    pane: SharedString,
}

fn rows<T: Clone + 'static>(values: impl Iterator<Item = T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(values.collect::<Vec<_>>()))
}

fn session_picks(sessions: &[SessionEntry], picks: &[String]) -> (ModelRc<bool>, ModelRc<i32>) {
    let mut shown = Vec::new();
    let flags = rows(sessions.iter().enumerate().map(|(index, session)| {
        let attached = session.running && picks.contains(&session.session_id);
        if attached {
            shown.push(index as i32);
        }
        attached
    }));
    (flags, ModelRc::new(VecModel::from(shown)))
}

fn session_cards(endpoint: &EndpointRequest, sessions: &[SessionEntry]) -> CatalogSessions {
    let address = &endpoint.config.address;
    let host = RemoteHost {
        address: address.host().as_ref().into(),
        port: i32::from(address.port()),
        user: endpoint.config.username.as_str().into(),
    };
    let label: SharedString = address.to_string().into();
    CatalogSessions {
        host,
        ids: rows(
            sessions
                .iter()
                .map(|session| session.session_id.as_str().into()),
        ),
        sessions: rows(sessions.iter().map(|session| SessionFixture {
            host: label.clone(),
            name: session.name.as_str().into(),
            initially_attached: false,
        })),
        rows: rows((0..sessions.len()).map(|index| index as i32)),
        running: rows(sessions.iter().map(|session| session.running)),
    }
}

fn workspace_cards(panes: &PaneCatalog) -> CatalogOverview {
    CatalogOverview {
        session_name: panes.session.name.as_str().into(),
        rows: rows((0..panes.workspaces.len()).map(|index| index as i32)),
        workspace_ids: rows(
            panes
                .workspaces
                .iter()
                .map(|w| w.workspace_id.as_str().into()),
        ),
        workspaces: rows(panes.workspaces.iter().map(|w| {
            use bkpr_foreground_transport::HarnessKind;
            let mut seen = HashSet::new();
            let mut projects = Vec::new();
            let pane_rows = rows(w.panes.iter().map(|p| {
                let project = p
                    .repository
                    .as_ref()
                    .map(|repo| {
                        let mut hasher = DefaultHasher::new();
                        repo.common_dir.hash(&mut hasher);
                        let project = ProjectFixture {
                            name: repo.name.as_str().into(),
                            accent: [
                                ProjectAccent::Blue,
                                ProjectAccent::Violet,
                                ProjectAccent::Green,
                            ][(hasher.finish() % 3) as usize],
                        };
                        if seen.insert(&repo.common_dir) {
                            projects.push(project.clone());
                        }
                        project
                    })
                    .unwrap_or_default();
                PaneFixture {
                    title: p.title.as_str().into(),
                    status: match p.program_state.as_deref() {
                        Some("working") => PaneState::Running,
                        Some("blocked") => PaneState::Waiting,
                        Some("done") => PaneState::Done,
                        Some("error") => PaneState::Failed,
                        Some("idle") => PaneState::Idle,
                        _ => PaneState::Unknown,
                    },
                    harness: match p.harness {
                        Some(HarnessKind::Claude) => Harness::Claude,
                        Some(HarnessKind::Codex) => Harness::Codex,
                        Some(HarnessKind::Omp) => Harness::Omp,
                        Some(HarnessKind::Agy) => Harness::Agy,
                        Some(HarnessKind::Opencode) => Harness::Opencode,
                        Some(HarnessKind::Cursor) => Harness::Cursor,
                        Some(HarnessKind::Copilot) => Harness::Copilot,
                        Some(HarnessKind::Aider) => Harness::Aider,
                        Some(HarnessKind::Cline) => Harness::Cline,
                        Some(HarnessKind::Goose) => Harness::Goose,
                        Some(HarnessKind::Pi) => Harness::Pi,
                        None => Harness::Unknown,
                    },
                    branch: p
                        .repository
                        .as_ref()
                        .and_then(|repo| repo.branch.as_deref())
                        .unwrap_or_default()
                        .into(),
                    project,
                    ..Default::default()
                }
            }));
            WorkspaceFixture {
                name: w.workspace_name.as_str().into(),
                panes: pane_rows,
                projects: ModelRc::new(VecModel::from(projects)),
                ..Default::default()
            }
        })),
        pane_ids: rows(
            panes
                .workspaces
                .iter()
                .map(|w| rows(w.panes.iter().map(|p| p.pane_id.as_str().into()))),
        ),
        pane_windows: rows(
            panes
                .workspaces
                .iter()
                .map(|w| rows(w.panes.iter().map(|p| p.window_name.as_str().into()))),
        ),
    }
}

/// Live session and pane chooser for one foreground Slint window. Selections carry
/// opaque backend IDs; labels and row positions never identify an attachment.
/// The host must park network activity on background or surface loss.
pub struct PaneBrowser {
    view: ForegroundPane,
    runtime: RefCell<ForegroundRuntime>,
    remotes: RefCell<Remotes>,
    connections: RefCell<Connections>,
    push: RefCell<push::Notifications>,
    prompts: RefCell<prompts::Prompts>,
    clipboard: RefCell<clipboard::Clipboard>,
    usage: RefCell<usage::Usage>,
    usage_thresholds: UsageThresholds,
    home_lookup: RefCell<Option<crate::FiniteWork>>,
    home_target: RefCell<Option<SharedString>>,
    attachment_export: RefCell<Option<chat::AttachmentExport>>,
    external_links: RefCell<Option<ExternalLinkHandler>>,
    attachment: RefCell<chat::AttachmentFlow>,
    selected_pane: RefCell<Option<SharedString>>,
    terminal_foreground: Cell<bool>,
    resume_chat: Cell<Option<ResumeChat>>,
    resume_terminal: Cell<bool>,
    backgrounded: Cell<bool>,
    refreshing: RefCell<Option<Refresh>>,
    page: Cell<Page>,
}

impl PaneBrowser {
    /// Bind navigation, caller-owned usage color policy and row selection without opening SSH.
    pub fn bind(view: &ForegroundPane, usage_thresholds: UsageThresholds) -> Result<Rc<Self>> {
        let owner = Rc::new(Self {
            view: view.clone_strong(),
            runtime: RefCell::new(ForegroundRuntime::new(view)?),
            remotes: RefCell::new(Remotes::default()),
            connections: RefCell::new(Connections::default()),
            push: RefCell::new(push::Notifications::default()),
            prompts: RefCell::new(prompts::Prompts::default()),
            clipboard: RefCell::new(clipboard::Clipboard::default()),
            usage: RefCell::new(usage::Usage::default()),
            usage_thresholds,
            home_lookup: RefCell::new(None),
            home_target: RefCell::new(None),
            attachment_export: RefCell::new(None),
            external_links: RefCell::new(None),
            attachment: RefCell::new(chat::AttachmentFlow::default()),
            selected_pane: RefCell::new(None),
            terminal_foreground: Cell::new(false),
            resume_chat: Cell::new(None),
            resume_terminal: Cell::new(false),
            backgrounded: Cell::new(false),
            refreshing: RefCell::new(None),
            page: Cell::new(Page::Home),
        });
        bkpr_mobile_preview::bind_foreground_catalog(view);
        view.set_native_focus_commits_preedit(cfg!(target_os = "android"));
        let weak = Rc::downgrade(&owner);
        view.on_manage_sessions(move || {
            if let Some(owner) = weak.upgrade() {
                owner.manage_sessions();
            }
        });
        let weak = Rc::downgrade(&owner);
        view.on_toggle_session(move |host, id, shown| {
            if let Some(owner) = weak.upgrade() {
                owner.toggle_session(&host, &id, shown);
            }
        });
        let weak = Rc::downgrade(&owner);
        view.on_open_session(move |host, id, workspace| {
            if let Some(owner) = weak.upgrade() {
                owner.open_session(&host, &id, workspace);
            }
        });
        let weak = Rc::downgrade(&owner);
        view.on_open_pane(move |workspace, pane| {
            if let Some(owner) = weak.upgrade() {
                owner.open_pane(&workspace, pane);
            }
        });
        let weak = Rc::downgrade(&owner);
        view.on_toggle_workspace(move |id, expanded| {
            if let Some(owner) = weak.upgrade() {
                owner.toggle_workspace(&id, expanded);
            }
        });
        let weak = Rc::downgrade(&owner);
        view.on_create_shell(move |id| {
            if let Some(owner) = weak.upgrade() {
                owner.create_shell(Some(id), None);
            }
        });
        let weak = Rc::downgrade(&owner);
        view.on_create_workspace(move |name| {
            let name = name.trim();
            if name.is_empty() || name.chars().any(char::is_control) {
                return "Enter a workspace name.".into();
            }
            if let Some(owner) = weak.upgrade() {
                owner.create_shell(None, Some(name.to_owned()));
            }
            "".into()
        });
        let weak = Rc::downgrade(&owner);
        view.on_resume_pane(move || {
            if let Some(owner) = weak.upgrade() {
                owner.resume_pane();
            }
        });
        let weak = Rc::downgrade(&owner);
        view.on_terminal_viewport_changed(move || {
            if let Some(owner) = weak.upgrade()
                && let Some(input) = owner.runtime.borrow().pane_input()
            {
                input.refresh_viewport();
            }
        });
        let weak = Rc::downgrade(&owner);
        view.on_terminal_activated(move || {
            if let Some(owner) = weak.upgrade()
                && owner.terminal_available()
                && let Some(input) = owner.runtime.borrow().pane_input()
            {
                input.activate_viewport();
            }
        });
        let weak = Rc::downgrade(&owner);
        view.on_terminal_text(move |text| {
            if !text.is_empty()
                && let Some(owner) = weak.upgrade()
            {
                owner.write_terminal(PaneInput::Text(text.to_string()));
            }
        });
        let weak = Rc::downgrade(&owner);
        view.on_terminal_key(move |key, modifiers, repeat| {
            if let Some(owner) = weak.upgrade()
                && let Ok(modifiers) = u16::try_from(modifiers)
            {
                owner.write_terminal(PaneInput::Key {
                    key: key.to_string(),
                    modifiers,
                    repeat,
                });
            }
        });
        let weak = Rc::downgrade(&owner);
        view.on_terminal_submit(move |text| {
            weak.upgrade()
                .is_some_and(|owner| owner.write_terminal(PaneInput::Submit(text.to_string())))
        });
        let weak = Rc::downgrade(&owner);
        view.on_navigate_back(move || {
            if let Some(owner) = weak.upgrade() {
                owner.back(true);
                owner.load_home_summaries();
            }
        });
        let weak = Rc::downgrade(&owner);
        view.on_outgoing_finished(move |page| {
            if let Some(owner) = weak.upgrade() {
                match page {
                    OutgoingPage::Pane => owner.runtime.borrow().clear_projection(),
                    OutgoingPage::Chat => owner.clear_reader_projection(),
                    OutgoingPage::Workspaces => {
                        owner.clear_session_projection();
                        owner.view.set_catalog_status("".into());
                    }
                }
            }
        });
        Self::bind_connections(&owner);
        Self::bind_push_controls(&owner);
        Self::bind_chat(&owner);
        Self::bind_prompts(&owner);
        Self::bind_usage(&owner);
        Ok(owner)
    }

    /// Report foreground window focus from the native host. Losing focus fences
    /// input immediately. A retained pane needs a fresh grant after focus returns.
    pub fn set_terminal_foreground(&self, foreground: bool) {
        self.terminal_foreground.set(foreground);
        if let Some(input) = self.runtime.borrow().pane_input() {
            input.set_foreground(foreground && self.page.get() == Page::Watching);
        }
        self.reconcile_prompts();
        self.reconcile_usage();
    }

    fn terminal_available(&self) -> bool {
        self.page.get() == Page::Watching
            && self.view.get_can_connect()
            && !self.view.get_backend_prompt_open()
            && self.terminal_foreground.get()
    }

    fn write_terminal(&self, command: PaneInput) -> bool {
        if self.terminal_available()
            && let Some(input) = self.runtime.borrow().pane_input()
        {
            return input.write(command);
        }
        false
    }

    /// Revoke terminal interaction on focus loss while retaining a visible pane watch.
    /// Background and surface loss additionally stop its transport.
    pub fn pause_focus(&self) {
        self.view.invoke_back_interrupted();
        self.pause_prompts();
        self.pause_usage();
        self.pause_discovery();
        self.cancel_home_lookup();
        self.pause_push();
        if self.page.get() == Page::Watching && !self.backgrounded.get() {
            if let Some(input) = self.runtime.borrow().pane_input() {
                input.set_foreground(false);
            }
            return;
        }
        if self.pause_pane_focus() {
            return;
        }
        let mut runtime = self.runtime.borrow_mut();
        runtime.pause();
        runtime.cancel_creation();
        drop(runtime);
        self.cancel_post();
        self.cancel_attachment_work(false);
        self.cancel_refresh();
        match self.page.get() {
            Page::History if self.pause_reader_watch() => {
                if !matches!(self.resume_chat.get(), Some(ResumeChat::Channels)) {
                    self.resume_chat.set(Some(ResumeChat::Watch));
                }
            }
            Page::LoadingChannels => {
                self.pause_channel_catalog();
                self.resume_chat.set(Some(ResumeChat::Channels));
            }
            Page::FindingPanes => self.back(false),
            _ => (),
        }
    }

    /// Resume foreground discovery and clean lifecycle-paused views.
    pub fn resume_focus(self: &Rc<Self>) {
        self.resume_discovery();
        self.load_home_summaries();
        if self.backgrounded.replace(false) && self.page.get() == Page::Workspaces {
            self.refresh_visible_workspaces();
        }
        self.reconcile_prompts();
        self.resume_usage();
        self.push_platform_changed();
        if let Some(resume) = self.resume_chat.take()
            && self.view.get_can_connect()
            && self.page.get() == Page::History
        {
            self.resume_reader(resume);
        }
        if self.view.get_can_connect() && self.page.get() == Page::History {
            self.resume_pending_attachment_upload();
        }
        if self.view.get_can_connect()
            && self.resume_terminal.replace(false)
            && self.page.get() == Page::PausedPane
        {
            self.resume_pane();
        }
    }

    /// Stop foreground I/O, retaining key-authenticated UI caches in this window.
    /// Never retain an SSH password or replay input from the retired watch.
    pub fn background(&self) {
        if self.page.get() == Page::Watching {
            self.resume_terminal.set(
                self.pane_retirement_notice().is_empty()
                    && self
                        .remotes
                        .borrow()
                        .selected()
                        .is_some_and(|catalog| !catalog.endpoint.identity.uses_visit_password()),
            );
        }
        self.backgrounded.set(true);
        self.pause_focus();
        loop {
            let host = self
                .remotes
                .borrow()
                .connected
                .iter()
                .find(|catalog| catalog.endpoint.identity.uses_visit_password())
                .map(|catalog| catalog.row.id.clone());
            let Some(host) = host else { break };
            self.rediscover_retired_host(&host);
            self.retire_remote(&host);
        }
    }

    /// Discard every visit, keeping durable enabled intent and exact session picks.
    pub fn suspend(&self) {
        self.cancel_attachment_work(true);
        self.backgrounded.set(false);
        self.view.invoke_back_interrupted();
        self.pause_prompts();
        self.pause_usage();
        self.pause_discovery();
        self.cancel_home_lookup();
        self.pause_push();
        self.view.set_profile_open(false);
        if self.remotes.borrow().connected.is_empty() && self.page.get() != Page::FindingPanes {
            return;
        }
        let notice = self.retirement_notice();
        let mut runtime = self.runtime.borrow_mut();
        runtime.pause();
        runtime.cancel_creation();
        drop(runtime);
        self.clear_reader();
        self.refreshing.take();
        self.remotes.take();
        self.clear_session_projection();
        self.view.set_catalog_status("".into());
        // Android's permission dialog can pause the activity. It retires SSH
        // visits just like backgrounding, but does not close app-local Settings.
        if self.page.get() != Page::Settings {
            self.show(Page::Home);
        }
        if !notice.is_empty() {
            self.pane_message("Remote visit paused.".into(), notice);
        }
        self.reset_discovered();
        self.publish_remotes();
    }

    /// End all foreground activity without changing saved connection intent.
    pub fn disconnect(&self) {
        self.suspend();
    }

    /// Cancel and join the shared watch worker after the event loop exits.
    pub fn shutdown(self) -> Result<()> {
        self.pause_discovery();
        self.pause_push();
        self.cancel_home_lookup();
        if let Some(lookup) = self.home_lookup.into_inner() {
            lookup.worker.join()?;
        }
        self.prompts.into_inner().shutdown()?;
        self.usage.into_inner().shutdown()?;
        self.remotes.take();
        self.runtime.into_inner().shutdown()
    }

    fn publish_remotes(&self) {
        let model = rows(
            self.remotes
                .borrow()
                .connected
                .iter()
                .map(|catalog| catalog.row.clone()),
        );
        self.view.set_connected_hosts(model);
        self.publish_connections();
        self.reconcile_prompts();
        self.reconcile_usage();
    }

    fn retire_remote(&self, host: &str) -> bool {
        if self.home_target.borrow().as_deref() == Some(host) {
            self.cancel_home_lookup();
        }
        self.view.invoke_back_interrupted();
        let selected = self.is_selected_remote(host);
        let notice = if selected {
            self.retirement_notice()
        } else {
            Default::default()
        };
        let refreshing = matches!(
            self.refreshing.borrow().as_ref(),
            Some(Refresh::Sessions(hosts)) if hosts.front().is_some_and(|id| id == host)
        );
        if selected || refreshing {
            let mut runtime = self.runtime.borrow_mut();
            runtime.pause();
            if selected {
                runtime.cancel_creation();
            }
        }
        if selected {
            self.clear_reader();
            self.refreshing.take();
            self.clear_session_projection();
            self.view.set_catalog_status("".into());
            self.show(Page::Manage);
            if !notice.is_empty() {
                self.pane_message("Remote visit ended.".into(), notice);
            }
        } else if refreshing {
            self.cancel_refresh();
        }
        let removed = self.remotes.borrow_mut().remove(host);
        if removed {
            self.publish_remotes();
        }
        removed
    }

    fn selected_authority_failed(self: &Rc<Self>, message: SharedString, notice: &str) {
        self.selected_host_failed(message, notice, true);
    }

    fn selected_host_failed(self: &Rc<Self>, message: SharedString, notice: &str, terminal: bool) {
        let selected = self.remotes.borrow().selected.clone();
        if let Some(host) = selected {
            let notice = if notice.is_empty() {
                self.retirement_notice()
            } else {
                notice
            };
            self.host_failed(&host, message.clone(), terminal);
            self.pane_message(message, notice);
        }
    }

    fn show(&self, page: Page) {
        if self.page.replace(page) == Page::Manage && page != Page::Manage {
            self.cancel_host_verification();
            self.cancel_password_prompt();
        }
        if page != Page::Home {
            self.cancel_home_lookup();
        }
        if page != Page::Workspaces {
            self.view.set_workspace_form_open(false);
            self.view.set_creating_workspace_content(false);
            self.view.set_workspace_creation_error("".into());
        }
        if !matches!(page, Page::Watching | Page::PausedPane) {
            self.selected_pane.take();
            self.view.set_pane_session("".into());
            self.view.set_pane_workspace("".into());
            self.view.set_pane_name("".into());
        }
        self.view.set_pane_paused(page == Page::PausedPane);
        self.view.set_route(match page {
            Page::Home => CatalogRoute::Sessions,
            Page::Manage => CatalogRoute::Manage,
            Page::Settings => CatalogRoute::Settings,
            Page::FindingPanes => CatalogRoute::OpeningSession,
            Page::Workspaces | Page::LoadingChannels | Page::History => CatalogRoute::Workspaces,
            Page::Watching | Page::PausedPane => CatalogRoute::Pane,
        });
        self.reconcile_usage();
    }

    fn set_loading(&self, page: Page, message: &str) {
        self.view.set_message(message.into());
        self.show(page);
    }

    fn manage_sessions(self: &Rc<Self>) {
        if self.page.get() != Page::Home || !self.view.get_can_connect() {
            return;
        }
        self.cancel_pending_tap();
        self.show(Page::Manage);
        self.prompt_for_pending_password();
        let hosts: VecDeque<_> = self
            .remotes
            .borrow()
            .connected
            .iter()
            .map(|catalog| catalog.row.id.clone())
            .collect();
        if !hosts.is_empty() {
            self.refreshing.replace(Some(Refresh::Sessions(hosts)));
            self.view.set_catalog_status("Refreshing sessions…".into());
            self.refresh_next_host();
        }
    }

    fn refresh_next_host(self: &Rc<Self>) {
        let next = {
            let mut refreshing = self.refreshing.borrow_mut();
            let Some(Refresh::Sessions(hosts)) = refreshing.as_mut() else {
                return;
            };
            let remotes = self.remotes.borrow();
            while hosts.front().is_some_and(|id| remotes.get(id).is_none()) {
                hosts.pop_front();
            }
            let Some(id) = hosts.front() else {
                self.view.set_catalog_status("".into());
                *refreshing = None;
                return;
            };
            (id.clone(), remotes.get(id).unwrap().endpoint.clone())
        };
        let (host, endpoint) = next;
        let weak = Rc::downgrade(self);
        let pending = host.clone();
        let started = self
            .runtime
            .borrow_mut()
            .refresh_sessions(endpoint, move |result| {
                if let Some(owner) = weak.upgrade() {
                    owner.complete_session_refresh(&pending, result);
                }
            });
        if let Err(error) = started {
            self.complete_session_refresh(&host, Err(error));
        }
    }

    fn complete_session_refresh(self: &Rc<Self>, host: &str, result: Result<Vec<SessionEntry>>) {
        {
            let mut refreshing = self.refreshing.borrow_mut();
            let Some(Refresh::Sessions(hosts)) = refreshing.as_mut() else {
                return;
            };
            if self.page.get() != Page::Manage || hosts.front().is_none_or(|id| id != host) {
                return;
            }
            hosts.pop_front();
        }
        match result {
            Ok(sessions) => {
                let connections = self.connections.borrow();
                let picks = connections.picks(host);
                let updated = {
                    let mut remotes = self.remotes.borrow_mut();
                    remotes.index(host).and_then(|index| {
                        let catalog = &mut remotes.connected[index];
                        catalog
                            .apply_sessions(sessions, picks)
                            .then(|| (index, catalog.row.clone()))
                    })
                };
                if let Some((index, row)) = updated {
                    self.view.get_connected_hosts().set_row_data(index, row);
                }
            }
            Err(error) => {
                let terminal = error.is::<AuthorityChanged>();
                self.host_failed(
                    host,
                    slint::format!("Could not refresh sessions: {error:#}"),
                    terminal,
                );
            }
        }
        self.refresh_next_host();
    }

    fn cancel_refresh(&self) {
        let status = match self.refreshing.take() {
            Some(Refresh::Sessions(_)) => "Showing cached sessions",
            Some(Refresh::Workspaces) if self.creation_unconfirmed() => CREATION_UNKNOWN,
            Some(Refresh::Workspaces) => "Showing cached workspaces",
            None => return,
        };
        self.view.set_catalog_status(status.into());
    }

    fn catalog_error(self: &Rc<Self>, error: anyhow::Error) {
        let terminal = error.is::<AuthorityChanged>();
        self.selected_host_failed(
            slint::format!("Could not read workspaces: {error:#}"),
            "",
            terminal,
        );
    }

    fn catalog_failed(self: &Rc<Self>, host: &str, session_id: &str, error: anyhow::Error) {
        if let Some(refused) = error.downcast_ref::<SessionRefused>() {
            self.session_refused(host, session_id, refused.to_string().into());
            return;
        }
        self.catalog_error(error);
    }

    fn session_refused(self: &Rc<Self>, host: &str, session_id: &str, notice: SharedString) {
        let visible = self
            .remotes
            .borrow()
            .get(host)
            .is_some_and(|catalog| catalog.attached_session(session_id).is_some());
        {
            let mut remotes = self.remotes.borrow_mut();
            if let Some(catalog) = remotes.get_mut(host) {
                catalog.select_panes(None);
                catalog.unavailable_summary(session_id, notice.clone());
            }
        }
        {
            let mut runtime = self.runtime.borrow_mut();
            runtime.pause();
            runtime.cancel_creation();
        }
        self.refreshing.take();
        self.back_to_home(false);
        if !visible {
            self.view.set_notification_notice(notice);
        }
        self.load_home_summaries();
    }

    fn open_session(self: &Rc<Self>, host: &str, id: &str, workspace: SharedString) {
        if self.page.get() != Page::Home || !self.view.get_can_connect() {
            return;
        }
        self.cancel_pending_tap();
        let mut borrowed = self.remotes.borrow_mut();
        let Some(c) = borrowed.get_mut(host) else {
            return;
        };
        let Some(selected) = c.attached_session(id).cloned() else {
            return;
        };
        let endpoint = c.endpoint.clone();
        self.view.set_catalog_sessions(c.row.sessions.clone());
        let previous = c.visit_index(id).and_then(|index| c.visits.remove(index));
        let usage_expanded = previous.as_ref().is_some_and(|visit| visit.usage_expanded);
        let warm = previous.as_ref().map(|visit| {
            self.publish_overview(visit);
            self.view.set_workspace_scroll(visit.scroll);
            visit.panes.clone()
        });
        c.select_panes(warm.clone());
        if let Some(visit) = previous {
            c.visits.push_front(visit);
        }
        let host = c.row.id.clone();
        borrowed.selected = Some(host.clone());
        drop(borrowed);
        self.view.set_usage_expanded(usage_expanded);

        self.view.set_locate_workspace("".into());
        let requested_cached = if warm.is_some() {
            self.refreshing.replace(Some(Refresh::Workspaces));
            self.view
                .set_catalog_status("Refreshing workspaces…".into());
            self.view.set_message("".into());
            self.show(Page::Workspaces);
            self.locate_workspace(&workspace)
        } else {
            self.clear_overview();
            self.set_loading(Page::FindingPanes, "Reading workspaces…");
            false
        };
        self.load_workspaces(host, endpoint, selected, warm, workspace, requested_cached);
    }

    fn refresh_visible_workspaces(self: &Rc<Self>) {
        let current = self.remotes.borrow().selected().and_then(|catalog| {
            let panes = catalog.panes.as_ref()?;
            let session = catalog
                .sessions
                .iter()
                .find(|entry| matches_session(panes, entry))?;
            Some((
                catalog.row.id.clone(),
                catalog.endpoint.clone(),
                session.clone(),
                panes.clone(),
            ))
        });
        if let Some((host, endpoint, session, panes)) = current {
            self.refreshing.replace(Some(Refresh::Workspaces));
            self.view
                .set_catalog_status("Refreshing workspaces…".into());
            self.load_workspaces(host, endpoint, session, Some(panes), "".into(), false);
        }
    }

    fn load_workspaces(
        self: &Rc<Self>,
        host: SharedString,
        endpoint: Arc<EndpointRequest>,
        selected: SessionEntry,
        warm: Option<Arc<PaneCatalog>>,
        workspace: SharedString,
        requested_cached: bool,
    ) {
        let session_id = selected.session_id.clone();
        let weak = Rc::downgrade(self);
        let started = self
            .runtime
            .borrow_mut()
            .panes(endpoint, selected, warm, move |result| {
                if let Some(owner) = weak.upgrade()
                    && owner.is_selected_remote(&host)
                {
                    owner.refreshing.take();
                    match result {
                        Ok(panes) => owner.apply_workspaces(panes, workspace, requested_cached),
                        Err(error) => owner.catalog_failed(&host, &session_id, error),
                    }
                }
            });
        if let Err(error) = started {
            self.refreshing.take();
            self.catalog_error(error);
        }
    }

    fn is_selected_remote(&self, host: &str) -> bool {
        self.remotes.borrow().selected.as_deref() == Some(host)
    }

    fn creation_unconfirmed(&self) -> bool {
        self.remotes.borrow().selected().is_some_and(|catalog| {
            catalog
                .panes
                .as_ref()
                .is_some_and(|panes| catalog.unconfirmed_creations.contains(&panes.session))
        })
    }

    fn create_shell(self: &Rc<Self>, workspace: Option<SharedString>, name: Option<String>) {
        if self.page.get() != Page::Workspaces
            || !self.view.get_can_connect()
            || self.view.get_creating_workspace_content()
            || self.refreshing.borrow().is_some()
        {
            return;
        }
        if self.creation_unconfirmed() {
            self.view
                .set_workspace_creation_error(CREATION_UNKNOWN.into());
            self.view.set_catalog_status(CREATION_UNKNOWN.into());
            return;
        }
        let remotes = self.remotes.borrow();
        let Some(remote) = remotes.selected() else {
            return;
        };
        let Some(panes) = remote.panes.clone() else {
            return;
        };
        let host = remote.row.id.clone();
        let endpoint = remote.endpoint.clone();
        drop(remotes);
        self.view.set_creating_workspace_content(true);
        self.view.set_workspace_creation_error("".into());
        self.view.set_catalog_status("Creating…".into());
        let weak = Rc::downgrade(self);
        let requested = workspace.clone().unwrap_or_default();
        let original = panes.clone();
        let original_endpoint = endpoint.clone();
        let result = self.runtime.borrow_mut().start_creation(
            move |cancelled| async move {
                Ok(create_shell(
                    &endpoint.config,
                    &endpoint.pin,
                    &endpoint.identity,
                    &panes.session,
                    workspace.as_deref(),
                    name,
                    Size {
                        cols: 80,
                        rows: 24,
                        cell_width: 8,
                        cell_height: 16,
                    },
                    std::time::Duration::from_secs(30),
                    async {
                        let _ = cancelled.await;
                    },
                )
                .await)
            },
            move |result| {
                let Some(owner) = weak.upgrade() else {
                    return;
                };
                let outcome =
                    result.unwrap_or_else(|error| CreationOutcome::Unknown(format!("{error:#}")));
                owner.complete_creation(&host, &original_endpoint, &original, outcome, requested);
            },
        );
        if let Err(error) = result {
            self.creation_rejected(format!("{error:#}"));
        }
    }

    fn complete_creation(
        &self,
        host: &str,
        endpoint: &Arc<EndpointRequest>,
        original: &Arc<PaneCatalog>,
        outcome: CreationOutcome,
        requested: SharedString,
    ) {
        let selected = self.is_selected_remote(host) && self.page.get() == Page::Workspaces;
        let mut remotes = self.remotes.borrow_mut();
        let Some(catalog) = remotes.get_mut(host).filter(|catalog| {
            Arc::ptr_eq(&catalog.endpoint, endpoint)
                && catalog
                    .sessions
                    .iter()
                    .any(|entry| matches_session(original, entry))
        }) else {
            return;
        };
        let current = selected
            && catalog
                .panes
                .as_ref()
                .is_some_and(|panes| Arc::ptr_eq(panes, original));
        match outcome {
            CreationOutcome::Accepted(panes) if current => {
                drop(remotes);
                self.view.set_creating_workspace_content(false);
                self.view.set_workspace_form_open(false);
                self.apply_workspaces(panes, requested, false);
            }
            CreationOutcome::Accepted(panes) => {
                // A receipt on the outgoing route can refresh that visit's
                // retained snapshot, but may not overwrite a later refresh.
                if catalog
                    .visit_index(&original.session.session_id)
                    .is_some_and(|index| Arc::ptr_eq(&catalog.visits[index].panes, original))
                {
                    catalog.cache_workspaces(panes);
                }
            }
            CreationOutcome::Rejected(error) if current => self.creation_rejected(error),
            CreationOutcome::Unknown(error) => {
                if !catalog.unconfirmed_creations.contains(&original.session) {
                    catalog.unconfirmed_creations.push(original.session.clone());
                }
                if selected
                    && catalog
                        .panes
                        .as_ref()
                        .is_some_and(|panes| panes.session == original.session)
                {
                    self.view.set_creating_workspace_content(false);
                    self.view.set_workspace_creation_error(slint::format!(
                        "{CREATION_UNKNOWN}\n{error}"
                    ));
                    self.view.set_catalog_status(CREATION_UNKNOWN.into());
                }
            }
            CreationOutcome::Rejected(_) => (),
        }
    }

    fn creation_rejected(&self, message: String) {
        self.view.set_creating_workspace_content(false);
        self.view
            .set_workspace_creation_error(message.as_str().into());
        self.view.set_catalog_status(message.into());
    }

    fn apply_workspaces(
        &self,
        panes: PaneCatalog,
        requested: SharedString,
        requested_cached: bool,
    ) {
        let mut borrowed = self.remotes.borrow_mut();
        let Some(c) = borrowed.selected_mut() else {
            return;
        };
        c.unconfirmed_creations
            .retain(|session| session.session_id != panes.session.session_id);
        let requested_exists = requested.is_empty()
            || panes
                .workspaces
                .iter()
                .any(|workspace| workspace.workspace_id == requested.as_str());
        let usage_expanded = if c.cache_workspaces(panes) {
            let visit = c.visits.front().expect("new workspace visit");
            let panes = visit.panes.clone();
            let expanded = visit.usage_expanded;
            c.select_panes(Some(panes));
            self.publish_overview(c.visits.front().expect("new workspace visit"));
            Some(expanded)
        } else {
            None
        };
        drop(borrowed);
        if let Some(expanded) = usage_expanded {
            self.view.set_usage_expanded(expanded);
        }
        self.view.set_catalog_status(if requested_exists {
            "".into()
        } else {
            "That workspace is no longer available.".into()
        });
        if self.page.get() == Page::FindingPanes {
            self.view.set_message("".into());
            self.show(Page::Workspaces);
        }
        if !requested_exists {
            self.view.set_locate_workspace("".into());
        } else if !requested_cached {
            self.locate_workspace(&requested);
        }
        self.reconcile_usage();
    }

    fn publish_overview(&self, visit: &WorkspaceVisit) {
        self.view.set_catalog_overview(visit.overview.clone());
        self.view.set_expanded_workspaces(visit.expanded.clone());
    }

    fn clear_overview(&self) {
        self.view.set_catalog_overview(Default::default());
        self.view.set_expanded_workspaces(Default::default());
        self.view.set_workspace_scroll(0.0);
        self.view.set_locate_workspace("".into());
        self.view.set_usage_accounts(Default::default());
        self.view.set_usage_requirements(Default::default());
        self.view.set_usage_notice("Usage unknown".into());
        self.view.set_usage_expanded(false);
        self.view.set_usage_cached(true);
    }

    fn locate_workspace(&self, id: &SharedString) -> bool {
        if id.is_empty() || !self.set_workspace_expanded(id, true) {
            return false;
        }
        self.view.set_locate_workspace(id.clone());
        true
    }

    fn toggle_workspace(&self, id: &str, expanded: bool) {
        if self.page.get() == Page::Workspaces && self.view.get_can_connect() {
            self.view.set_locate_workspace("".into());
            self.set_workspace_expanded(id, expanded);
        }
    }

    fn set_workspace_expanded(&self, id: &str, expanded: bool) -> bool {
        let borrowed = self.remotes.borrow();
        let Some(visit) = borrowed.selected().and_then(|c| c.visits.front()) else {
            return false;
        };
        let Some(index) = visit.workspace_index(id) else {
            return false;
        };
        if visit.expanded.row_data(index) != Some(expanded) {
            visit.expanded.set_row_data(index, expanded);
        }
        true
    }

    fn save_workspace_scroll(&self) {
        if let Some(visit) = self
            .remotes
            .borrow_mut()
            .selected_mut()
            .and_then(|c| c.visits.front_mut())
        {
            visit.scroll = self.view.get_workspace_scroll();
        }
    }

    fn select_workspace(&self, id: &str) -> bool {
        if self.page.get() != Page::Workspaces || !self.view.get_can_connect() {
            return false;
        }
        if self.view.get_creating_workspace_content() {
            return false;
        }
        let mut borrowed = self.remotes.borrow_mut();
        let Some(c) = borrowed.selected_mut() else {
            return false;
        };
        let Some(index) = c
            .panes
            .as_ref()
            .and_then(|p| p.workspaces.iter().position(|w| w.workspace_id == id))
        else {
            return false;
        };
        if c.workspace != Some(index) {
            c.workspace = Some(index);
            c.chat = Chat::default();
        }
        if self.refreshing.borrow().is_some() {
            self.runtime.borrow_mut().pause();
            self.cancel_refresh();
        }
        self.view.set_locate_workspace("".into());
        true
    }

    fn open_pane(self: &Rc<Self>, workspace: &str, id: SharedString) {
        if !self.select_workspace(workspace) {
            return;
        }
        let Some((pane, breadcrumbs)) = self.pane_request(id.as_str()) else {
            return;
        };
        self.save_workspace_scroll();
        self.selected_pane.replace(Some(id));
        self.watch_pane(pane, breadcrumbs);
    }

    fn pane_request(&self, id: &str) -> Option<(PaneRequest, Breadcrumbs)> {
        let catalog = self.remotes.borrow();
        let catalog = catalog.selected()?;
        let panes = catalog.panes.as_ref()?;
        let workspace = panes.workspaces.get(catalog.workspace?)?;
        let pane = workspace.panes.iter().find(|pane| pane.pane_id == id)?;
        Some((
            PaneRequest {
                endpoint: catalog.endpoint.clone(),
                session: panes.session.clone().into(),
                pane: pane.pane_id.clone(),
            },
            Breadcrumbs {
                session: panes.session.name.as_str().into(),
                workspace: workspace.workspace_name.as_str().into(),
                pane: pane.title.as_str().into(),
            },
        ))
    }

    fn pane_retirement_notice(&self) -> &'static str {
        self.runtime
            .borrow()
            .pane_input()
            .map_or("", super::Input::retirement_notice)
    }

    fn retirement_notice(&self) -> &'static str {
        let pane = self.pane_retirement_notice();
        if pane.is_empty() {
            self.post_retirement_notice()
        } else {
            pane
        }
    }

    fn pane_message(&self, message: SharedString, notice: &str) {
        self.view.set_message(if notice.is_empty() {
            message
        } else if message.is_empty() {
            notice.into()
        } else {
            slint::format!("{message}\n{notice}")
        });
    }

    fn finish_pane(&self, message: SharedString, notice: &str) {
        let scroll = self
            .remotes
            .borrow()
            .selected()
            .and_then(|catalog| catalog.visits.front().map(|visit| visit.scroll));
        self.show(Page::Workspaces);
        if let Some(scroll) = scroll {
            self.view.set_workspace_scroll(scroll);
        }
        self.pane_message(message, notice);
    }

    fn pause_pane_focus(&self) -> bool {
        match self.page.get() {
            Page::Watching => {
                let notice = self.pane_retirement_notice();
                self.runtime.borrow_mut().pause();
                self.pane_message("Pane watching paused.".into(), notice);
                self.show(Page::PausedPane);
                true
            }
            Page::PausedPane => true,
            _ => false,
        }
    }

    fn resume_pane(self: &Rc<Self>) {
        if self.page.get() != Page::PausedPane || !self.view.get_can_connect() {
            return;
        }
        let pane = self
            .selected_pane
            .borrow()
            .as_ref()
            .and_then(|id| self.pane_request(id.as_str()));
        if let Some((pane, breadcrumbs)) = pane {
            self.watch_pane(pane, breadcrumbs);
        }
    }

    fn watch_pane(self: &Rc<Self>, pane: PaneRequest, breadcrumbs: Breadcrumbs) {
        self.resume_terminal.set(false);
        let Some(host) = self.remotes.borrow().selected.clone() else {
            return;
        };
        self.set_loading(Page::Watching, "Opening pane…");
        let (clipboard, clipboard_commands) = self
            .prepare_clipboard()
            .map(|(sender, receiver)| {
                (
                    (
                        sender,
                        slint::format!(
                            "{}@{} › {} › {} › {}",
                            pane.endpoint.config.username,
                            pane.endpoint.config.address,
                            breadcrumbs.session,
                            breadcrumbs.workspace,
                            breadcrumbs.pane
                        ),
                    ),
                    receiver,
                )
            })
            .unzip();
        self.view.set_pane_session(breadcrumbs.session);
        self.view.set_pane_workspace(breadcrumbs.workspace);
        self.view.set_pane_name(breadcrumbs.pane);
        let weak = Rc::downgrade(self);
        let started = self.runtime.borrow_mut().attach_controlled(
            &self.view,
            pane,
            self.terminal_foreground.get(),
            clipboard_commands,
            move |result| {
                let Some(owner) = weak
                    .upgrade()
                    .filter(|owner| owner.is_selected_remote(&host))
                else {
                    return;
                };
                let notice = owner.view.get_terminal_input_status();
                match result {
                    Ok(()) => owner.finish_pane("Pane closed.".into(), &notice),
                    Err(error) if error.is::<SessionRefused>() => {
                        owner.finish_pane(slint::format!("{error:#}"), &notice);
                    }
                    Err(error) => {
                        let terminal = error.is::<AuthorityChanged>();
                        owner.selected_host_failed(
                            slint::format!("Pane watch ended: {error:#}"),
                            &notice,
                            terminal,
                        );
                    }
                }
            },
        );
        if let Err(error) = started {
            self.finish_pane(slint::format!("Could not open pane: {error:#}"), "");
        } else if let Some((sender, context)) = clipboard {
            let foreground = self
                .runtime
                .borrow()
                .pane_input()
                .expect("started controlled pane")
                .foreground();
            if let Err(error) = self.bind_clipboard(sender, foreground, context) {
                self.runtime.borrow_mut().pause();
                self.finish_pane(
                    slint::format!("Clipboard consent unavailable: {error:#}"),
                    "",
                );
            }
        }
    }

    fn back(&self, preserve_paint: bool) {
        match self.page.get() {
            Page::Home => (),
            Page::Settings => self.show(Page::Home),
            Page::Manage => {
                if self.refreshing.take().is_some() {
                    self.runtime.borrow_mut().pause();
                }
                self.view.set_catalog_status("".into());
                self.view.set_message("".into());
                self.show(Page::Home);
            }
            Page::FindingPanes => {
                self.runtime.borrow_mut().pause();
                self.back_to_home(preserve_paint);
            }
            Page::Workspaces => {
                self.save_workspace_scroll();
                if self.refreshing.take().is_some() {
                    self.runtime.borrow_mut().pause();
                }
                self.back_to_home(preserve_paint);
            }
            Page::Watching | Page::PausedPane => {
                let notice: SharedString = if self.page.get() == Page::Watching {
                    self.pane_retirement_notice().into()
                } else {
                    self.view.get_terminal_input_status()
                };
                // Fence writes and stop projection now. Only the already-painted
                // scene stays until the outgoing card is hidden.
                if preserve_paint {
                    self.runtime.borrow_mut().revoke();
                } else {
                    self.runtime.borrow_mut().pause();
                }
                self.finish_pane("".into(), &notice);
            }
            Page::LoadingChannels | Page::History => {
                self.runtime.borrow_mut().pause();
                if self.page.get() == Page::History {
                    self.retain_reader();
                }
                if preserve_paint {
                    self.leave_reader();
                } else {
                    self.clear_reader();
                }
                self.view.set_message("".into());
                self.show(Page::Workspaces);
            }
        }
    }

    fn back_to_home(&self, preserve_paint: bool) {
        self.runtime.borrow_mut().cancel_creation();
        let removed = {
            let mut remotes = self.remotes.borrow_mut();
            let selected = remotes.selected.take();
            selected.is_some_and(|host| {
                remotes
                    .get(&host)
                    .is_some_and(|catalog| catalog.notification_only)
                    && remotes.remove(&host)
            })
        };
        if removed {
            self.publish_remotes();
        }
        if !preserve_paint {
            self.clear_session_projection();
            self.view.set_catalog_status("".into());
        }
        self.view.set_message("".into());
        self.show(Page::Home);
    }

    fn clear_session_projection(&self) {
        self.view.set_catalog_sessions(Default::default());
        self.clear_overview();
    }
}
