//! Foreground-only navigation of authenticated SSH endpoints.

mod chat;
use super::{
    AuthorityChanged, EndpointRequest, ForegroundRuntime, PaneCatalog, PaneInput, PaneRequest,
    SessionEntry,
};
use anyhow::Result;
use bkpr_mobile_preview::{
    CatalogOverview, CatalogRoute, CatalogSessions, ConnectedRemote, ForegroundPane, PaneFixture,
    RemoteHost, SessionFixture, WorkspaceFixture,
};
use chat::{Chat, Composer, RetainedChat};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    rc::Rc,
    sync::Arc,
};

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Home,
    Manage,
    FindingPanes,
    Workspaces,
    LoadingChannels,
    History,
    Watching,
    PausedPane,
}

enum Refresh {
    Sessions {
        hosts: VecDeque<SharedString>,
        cached: bool,
    },
    Workspaces,
}

const RETAINED_SESSIONS: usize = 4;

struct WorkspaceVisit {
    panes: Arc<PaneCatalog>,
    overview: CatalogOverview,
    expanded: ModelRc<bool>,
    scroll: f32,
}

impl WorkspaceVisit {
    fn new(panes: PaneCatalog, previous: Option<&Self>) -> Self {
        let expanded = match previous {
            Some(previous) => previous.expansion_for(&panes),
            None => rows(std::iter::repeat_n(false, panes.workspaces.len())),
        };
        Self {
            overview: workspace_cards(&panes),
            panes: Arc::new(panes),
            expanded,
            scroll: previous.map_or(0.0, |visit| visit.scroll),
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
    sessions: Vec<SessionEntry>,
    visits: VecDeque<WorkspaceVisit>,
    panes: Option<Arc<PaneCatalog>>,
    workspace: Option<usize>,
    chat: Chat,
    retained_chat: Option<RetainedChat>,
    composer: Composer,
}

impl Catalog {
    fn new(id: SharedString, endpoint: Arc<EndpointRequest>, sessions: Vec<SessionEntry>) -> Self {
        let row = ConnectedRemote {
            id,
            sessions: session_cards(&endpoint, &sessions),
            attachment_flags: rows(std::iter::repeat_n(false, sessions.len())),
            shown: rows(std::iter::empty()),
            summaries: rows(std::iter::repeat_n(
                CatalogOverview::default(),
                sessions.len(),
            )),
        };
        Self {
            row,
            endpoint,
            sessions,
            visits: VecDeque::new(),
            panes: None,
            workspace: None,
            chat: Chat::default(),
            retained_chat: None,
            composer: Composer::default(),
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

    fn set_attached(&mut self, id: &str, shown: bool) {
        let Some(index) = self.session_index(id) else {
            return;
        };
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
            if let Some(visit) = self.visit_index(id) {
                self.visits.remove(visit);
                self.row
                    .summaries
                    .set_row_data(index, CatalogOverview::default());
            }
            if self
                .panes
                .as_ref()
                .is_some_and(|p| p.session.session_id == id)
            {
                self.select_panes(None);
            }
        }
        self.row.attachment_flags.set_row_data(index, shown);
    }

    fn apply_sessions(&mut self, sessions: Vec<SessionEntry>) -> bool {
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
        let mut attached = vec![false; sessions.len()];
        let shown = rows(self.row.shown.iter().filter_map(|index| {
            let old = &self.sessions[index as usize];
            let &index = indices.get(old.session_id.as_str())?;
            if sessions[index] != *old {
                return None;
            }
            attached[index] = true;
            Some(index as i32)
        }));
        let still_known = |panes: &PaneCatalog| {
            indices
                .get(panes.session.session_id.as_str())
                .is_some_and(|&index| matches_session(panes, &sessions[index]))
        };
        self.visits.retain(|visit| still_known(&visit.panes));
        if self.panes.as_ref().is_some_and(|panes| !still_known(panes)) {
            self.select_panes(None);
        }
        let mut summaries = vec![CatalogOverview::default(); sessions.len()];
        for visit in &self.visits {
            let index = indices[visit.panes.session.session_id.as_str()];
            summaries[index] = visit.overview.clone();
        }
        self.row.sessions = session_cards(&self.endpoint, &sessions);
        self.row.attachment_flags = ModelRc::new(VecModel::from(attached));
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

fn session_cards(endpoint: &EndpointRequest, sessions: &[SessionEntry]) -> CatalogSessions {
    let address = endpoint.config.address;
    let host = RemoteHost {
        address: address.ip().to_string().into(),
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
        workspaces: rows(panes.workspaces.iter().map(|w| WorkspaceFixture {
            name: w.workspace_name.as_str().into(),
            panes: rows(w.panes.iter().map(|p| PaneFixture {
                title: p.title.as_str().into(),
                ..Default::default()
            })),
            ..Default::default()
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
/// The host must revoke all visits on background or surface loss.
pub struct PaneBrowser {
    view: ForegroundPane,
    runtime: RefCell<ForegroundRuntime>,
    remotes: RefCell<Remotes>,
    connecting: RefCell<Option<SharedString>>,
    selected_pane: RefCell<Option<SharedString>>,
    terminal_foreground: Cell<bool>,
    resume_chat: Cell<bool>,
    refreshing: RefCell<Option<Refresh>>,
    page: Cell<Page>,
}

impl PaneBrowser {
    /// Bind navigation and row selection without loading credentials or opening SSH.
    pub fn bind(view: &ForegroundPane) -> Result<Rc<Self>> {
        let owner = Rc::new(Self {
            view: view.clone_strong(),
            runtime: RefCell::new(ForegroundRuntime::new(view)?),
            remotes: RefCell::new(Remotes::default()),
            connecting: RefCell::new(None),
            selected_pane: RefCell::new(None),
            terminal_foreground: Cell::new(false),
            resume_chat: Cell::new(false),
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
        view.on_resume_pane(move || {
            if let Some(owner) = weak.upgrade() {
                owner.resume_pane();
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
                owner.back();
            }
        });
        Self::bind_chat(&owner);
        Ok(owner)
    }

    /// Begin an explicit visit to one saved remote. Load and freeze its endpoint,
    /// pin and user identity off-thread without starting or resuming any session.
    /// An already connected remote or an outstanding Connect is left unchanged.
    pub fn connect(
        self: &Rc<Self>,
        host_id: String,
        load: impl FnOnce() -> Result<EndpointRequest> + Send + 'static,
    ) {
        if self.page.get() != Page::Manage
            || !self.view.get_can_connect()
            || self.connecting.borrow().is_some()
            || self.remotes.borrow().index(&host_id).is_some()
        {
            return;
        }
        self.refreshing.take();
        self.view.set_catalog_status("".into());
        self.view.set_message("".into());
        let host_id = SharedString::from(host_id);
        self.connecting.replace(Some(host_id.clone()));
        self.publish_activity();
        let weak = Rc::downgrade(self);
        let pending = host_id.clone();
        let started = self.runtime.borrow_mut().sessions(load, move |result| {
            if let Some(owner) = weak.upgrade() {
                owner.complete_connect(pending, result);
            }
        });
        if let Err(error) = started {
            self.complete_connect(host_id, Err(error));
        }
    }

    fn complete_connect(
        &self,
        host: SharedString,
        result: Result<(Arc<EndpointRequest>, Vec<SessionEntry>)>,
    ) {
        if self.page.get() != Page::Manage
            || self.connecting.borrow().as_deref() != Some(host.as_str())
        {
            return;
        }
        self.connecting.take();
        match result {
            Ok((endpoint, sessions)) => {
                self.remotes
                    .borrow_mut()
                    .connected
                    .push(Catalog::new(host, endpoint, sessions));
                self.publish_remotes();
            }
            Err(error) => {
                self.view
                    .set_message(slint::format!("Could not connect: {error:#}"));
                self.publish_activity();
            }
        }
    }

    /// Report foreground window focus from the native host. Losing focus fences
    /// input immediately. A retained pane needs a fresh grant after focus returns.
    pub fn set_terminal_foreground(&self, foreground: bool) {
        self.terminal_foreground.set(foreground);
        if let Some(input) = self.runtime.borrow().pane_input() {
            input.set_foreground(foreground && self.page.get() == Page::Watching);
        }
    }

    fn terminal_available(&self) -> bool {
        self.page.get() == Page::Watching
            && self.view.get_can_connect()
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

    /// Cancel I/O when the current surface temporarily loses focus. Only a
    /// previously selected chat is eligible for automatic foreground resync.
    pub fn pause_focus(&self) {
        if self.pause_pane_focus() {
            return;
        }
        self.runtime.borrow_mut().pause();
        self.cancel_post();
        self.cancel_refresh();
        match self.page.get() {
            Page::History if self.pause_reader_watch() => self.resume_chat.set(true),
            Page::LoadingChannels => self.pause_channel_catalog(),
            Page::FindingPanes => self.back(),
            Page::Manage if self.connecting.take().is_some() => {
                self.publish_activity();
            }
            _ => (),
        }
    }

    /// Resync the same visible chat after transient focus loss on the same
    /// foreground surface. No terminal view or other lookup is resumed.
    pub fn resume_focus(self: &Rc<Self>) {
        if self.resume_chat.replace(false)
            && self.view.get_can_connect()
            && self.page.get() == Page::History
        {
            self.watch_history();
        }
    }

    /// End every foreground visit on actual background or surface loss.
    /// An already disconnected window keeps its current navigation route.
    pub fn suspend(&self) {
        if self.connecting.borrow().is_some() || !self.remotes.borrow().connected.is_empty() {
            self.disconnect();
        } else {
            self.view.set_profile_open(false);
        }
    }

    /// Revoke all visits and cancel any lookup or watch. No cached target can be
    /// used until the user explicitly connects again.
    pub fn disconnect(&self) {
        let notice = self.pane_retirement_notice();
        self.runtime.borrow_mut().pause();
        self.clear_reader();
        self.refreshing.take();
        self.connecting.take();
        self.view.set_profile_open(false);
        self.remotes.take();
        self.publish_remotes();
        self.clear_session_projection();
        self.view.set_catalog_status("".into());
        self.show(Page::Manage);
        self.pane_message("Disconnected".into(), notice);
    }

    /// End only this saved remote's visit or pending connect.
    pub fn disconnect_remote(&self, host: &str) {
        let notice = if self.is_selected_remote(host) {
            self.pane_retirement_notice()
        } else {
            ""
        };
        if self.retire_remote(host) && self.page.get() == Page::Manage {
            self.pane_message("Disconnected".into(), notice);
        }
    }

    /// Invalidate the exact visit before changing or deleting its saved authority.
    pub fn invalidate_remote(&self, host: &str) {
        self.retire_remote(host);
    }

    /// Cancel and join the shared SSH worker after the event loop exits.
    /// A running UI should call [`Self::disconnect`] instead.
    pub fn shutdown(self) -> Result<()> {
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
        self.publish_activity();
    }

    fn publish_activity(&self) {
        let connecting = self.connecting.borrow().clone();
        let active = connecting.is_some() || !self.remotes.borrow().connected.is_empty();
        self.view
            .set_connecting_host(connecting.unwrap_or_default());
        self.view.set_active(active);
    }

    fn retire_remote(&self, host: &str) -> bool {
        let selected = self.is_selected_remote(host);
        let connecting = self.connecting.borrow().as_deref() == Some(host);
        let refreshing = matches!(
            self.refreshing.borrow().as_ref(),
            Some(Refresh::Sessions { hosts, .. })
                if hosts.front().is_some_and(|id| id == host)
        );
        if selected || connecting || refreshing {
            self.runtime.borrow_mut().pause();
        }
        if connecting {
            self.connecting.take();
        }
        if selected {
            self.clear_reader();
            self.refreshing.take();
            self.clear_session_projection();
            self.view.set_catalog_status("".into());
            self.show(Page::Manage);
        } else if refreshing {
            self.cancel_refresh();
        }
        let removed = self.remotes.borrow_mut().remove(host);
        if removed {
            self.publish_remotes();
        } else if connecting {
            self.publish_activity();
        }
        removed || connecting
    }

    fn selected_authority_failed(&self, message: SharedString, notice: &str) {
        let selected = self.remotes.borrow().selected.clone();
        if let Some(host) = selected {
            self.retire_remote(&host);
            self.pane_message(message, notice);
        }
    }

    fn show(&self, page: Page) {
        self.page.set(page);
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
            Page::FindingPanes => CatalogRoute::OpeningSession,
            Page::Workspaces | Page::LoadingChannels | Page::History => CatalogRoute::Workspaces,
            Page::Watching | Page::PausedPane => CatalogRoute::Pane,
        });
    }

    fn set_loading(&self, page: Page, message: &str) {
        self.view.set_message(message.into());
        self.show(page);
    }

    fn manage_sessions(self: &Rc<Self>) {
        if self.page.get() != Page::Home || !self.view.get_can_connect() {
            return;
        }
        self.show(Page::Manage);
        let hosts: VecDeque<_> = self
            .remotes
            .borrow()
            .connected
            .iter()
            .map(|catalog| catalog.row.id.clone())
            .collect();
        if !hosts.is_empty() {
            self.refreshing.replace(Some(Refresh::Sessions {
                hosts,
                cached: false,
            }));
            self.view.set_catalog_status("Refreshing sessions…".into());
            self.refresh_next_host();
        }
    }

    fn refresh_next_host(self: &Rc<Self>) {
        let next = {
            let mut refreshing = self.refreshing.borrow_mut();
            let Some(Refresh::Sessions { hosts, cached }) = refreshing.as_mut() else {
                return;
            };
            let remotes = self.remotes.borrow();
            while hosts.front().is_some_and(|id| remotes.get(id).is_none()) {
                hosts.pop_front();
            }
            let Some(id) = hosts.front() else {
                self.view.set_catalog_status(if *cached {
                    "Couldn't refresh sessions · Showing cached results".into()
                } else {
                    "".into()
                });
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
        let changed_authority = result.as_ref().is_err_and(|e| e.is::<AuthorityChanged>());
        {
            let mut refreshing = self.refreshing.borrow_mut();
            let Some(Refresh::Sessions { hosts, cached }) = refreshing.as_mut() else {
                return;
            };
            if self.page.get() != Page::Manage || hosts.front().is_none_or(|id| id != host) {
                return;
            }
            hosts.pop_front();
            *cached |= result.is_err() && !changed_authority;
        }
        match result {
            Ok(sessions) => {
                let updated = {
                    let mut remotes = self.remotes.borrow_mut();
                    remotes.index(host).and_then(|index| {
                        let catalog = &mut remotes.connected[index];
                        catalog
                            .apply_sessions(sessions)
                            .then(|| (index, catalog.row.clone()))
                    })
                };
                if let Some((index, row)) = updated {
                    self.view.get_connected_hosts().set_row_data(index, row);
                }
            }
            Err(error) if changed_authority => {
                self.retire_remote(host);
                self.view
                    .set_message(slint::format!("Connection authority changed: {error:#}"));
            }
            Err(_) => (),
        }
        self.refresh_next_host();
    }

    fn cancel_refresh(&self) {
        let status = match self.refreshing.take() {
            Some(Refresh::Sessions { .. }) => "Showing cached sessions",
            Some(Refresh::Workspaces) => "Showing cached workspaces",
            None => return,
        };
        self.view.set_catalog_status(status.into());
    }

    fn catalog_failed(&self, error: anyhow::Error) {
        if error.is::<AuthorityChanged>() {
            self.selected_authority_failed(
                slint::format!("Connection authority changed: {error:#}"),
                "",
            );
            return;
        }
        match self.page.get() {
            Page::Workspaces => self
                .view
                .set_catalog_status("Couldn't refresh workspaces · Showing cached results".into()),
            Page::FindingPanes => self
                .view
                .set_message(slint::format!("Couldn't read workspaces: {error:#}")),
            _ => (),
        }
    }

    fn toggle_session(&self, host: &str, id: &str, shown: bool) {
        if self.page.get() != Page::Manage || !self.view.get_can_connect() {
            return;
        }
        if let Some(catalog) = self.remotes.borrow_mut().get_mut(host) {
            catalog.set_attached(id, shown);
        }
    }

    fn open_session(self: &Rc<Self>, host: &str, id: &str, workspace: SharedString) {
        if self.page.get() != Page::Home || !self.view.get_can_connect() {
            return;
        }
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
                        Err(error) => owner.catalog_failed(error),
                    }
                }
            });
        if let Err(error) = started {
            self.refreshing.take();
            self.catalog_failed(error);
        }
    }

    fn is_selected_remote(&self, host: &str) -> bool {
        self.remotes.borrow().selected.as_deref() == Some(host)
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
        let previous = c.visit_index(&panes.session.session_id);
        let requested_exists = requested.is_empty()
            || panes
                .workspaces
                .iter()
                .any(|workspace| workspace.workspace_id == requested.as_str());
        let unchanged = previous.is_some_and(|index| *c.visits[index].panes == panes);
        if !unchanged {
            let previous = previous.and_then(|index| c.visits.remove(index));
            let visit = WorkspaceVisit::new(panes, previous.as_ref());
            c.select_panes(Some(visit.panes.clone()));
            self.publish_overview(&visit);
            let summaries = &c.row.summaries;
            if let Some(index) = c
                .sessions
                .iter()
                .position(|session| matches_session(&visit.panes, session))
            {
                summaries.set_row_data(index, visit.overview.clone());
            }
            if c.visits.len() == RETAINED_SESSIONS
                && let Some(evicted) = c.visits.pop_back()
                && let Some(index) = c
                    .sessions
                    .iter()
                    .position(|session| matches_session(&evicted.panes, session))
            {
                summaries.set_row_data(index, CatalogOverview::default());
            }
            c.visits.push_front(visit);
        }
        drop(borrowed);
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
        let Some(host) = self.remotes.borrow().selected.clone() else {
            return;
        };
        self.set_loading(Page::Watching, "Opening pane…");
        self.view.set_pane_session(breadcrumbs.session);
        self.view.set_pane_workspace(breadcrumbs.workspace);
        self.view.set_pane_name(breadcrumbs.pane);
        let weak = Rc::downgrade(self);
        let started = self.runtime.borrow_mut().attach_controlled(
            &self.view,
            pane,
            self.terminal_foreground.get(),
            move |result| {
                let Some(owner) = weak
                    .upgrade()
                    .filter(|owner| owner.is_selected_remote(&host))
                else {
                    return;
                };
                let notice = owner.view.get_terminal_input_status();
                let message = match result {
                    Err(error) if error.is::<AuthorityChanged>() => {
                        owner.selected_authority_failed(
                            slint::format!("Connection ended: {error:#}"),
                            &notice,
                        );
                        return;
                    }
                    Err(error) => slint::format!("Pane watch ended: {error:#}"),
                    Ok(()) => "Pane closed.".into(),
                };
                owner.finish_pane(message, &notice);
            },
        );
        if let Err(error) = started {
            self.finish_pane(slint::format!("Could not open pane: {error:#}"), "");
        }
    }

    fn back(&self) {
        match self.page.get() {
            Page::Home => (),
            Page::Manage => {
                let cancelled_connect = self.connecting.take().is_some();
                if self.refreshing.take().is_some() || cancelled_connect {
                    self.runtime.borrow_mut().pause();
                }
                if cancelled_connect {
                    self.publish_activity();
                }
                self.view.set_catalog_status("".into());
                self.view.set_message("".into());
                self.show(Page::Home);
            }
            Page::FindingPanes => {
                self.runtime.borrow_mut().pause();
                self.back_to_home();
            }
            Page::Workspaces => {
                self.save_workspace_scroll();
                if self.refreshing.take().is_some() {
                    self.runtime.borrow_mut().pause();
                }
                self.back_to_home();
            }
            Page::Watching | Page::PausedPane => {
                let notice: SharedString = if self.page.get() == Page::Watching {
                    self.pane_retirement_notice().into()
                } else {
                    self.view.get_terminal_input_status()
                };
                self.runtime.borrow_mut().pause();
                self.finish_pane("".into(), &notice);
            }
            Page::LoadingChannels | Page::History => {
                self.runtime.borrow_mut().pause();
                if self.page.get() == Page::History {
                    self.retain_reader();
                }
                self.clear_reader();
                self.view.set_message("".into());
                self.show(Page::Workspaces);
            }
        }
    }

    fn back_to_home(&self) {
        self.remotes.borrow_mut().selected = None;
        self.clear_session_projection();
        self.view.set_catalog_status("".into());
        self.view.set_message("".into());
        self.show(Page::Home);
    }

    fn clear_session_projection(&self) {
        self.view.set_catalog_sessions(Default::default());
        self.clear_overview();
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
