//! Foreground-only navigation of an authenticated SSH endpoint.

mod chat;
use super::{
    AuthorityChanged, EndpointRequest, ForegroundRuntime, PaneCatalog, PaneInput, PaneRequest,
    SessionEntry,
};
use anyhow::Result;
use bkpr_mobile_preview::{
    CatalogOverview, CatalogRoute, CatalogSessions, ForegroundPane, PaneFixture, RemoteHost,
    SessionFixture, WorkspaceFixture,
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
    FindingSessions,
    FindingPanes,
    Workspaces,
    LoadingChannels,
    History,
    Watching,
    PausedPane,
}

#[derive(Clone, Copy)]
enum Refresh {
    Sessions,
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
        sample: false,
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
/// The host must revoke this visit on background or surface loss.
pub struct PaneBrowser {
    view: ForegroundPane,
    runtime: RefCell<ForegroundRuntime>,
    catalog: RefCell<Option<Catalog>>,
    selected_pane: RefCell<Option<SharedString>>,
    terminal_foreground: Cell<bool>,
    resume_chat: Cell<bool>,
    refreshing: Cell<Option<Refresh>>,
    page: Cell<Page>,
}

impl PaneBrowser {
    /// Bind navigation and row selection without loading credentials or opening SSH.
    pub fn bind(view: &ForegroundPane) -> Result<Rc<Self>> {
        let owner = Rc::new(Self {
            view: view.clone_strong(),
            runtime: RefCell::new(ForegroundRuntime::new(view)?),
            catalog: RefCell::new(None),
            selected_pane: RefCell::new(None),
            terminal_foreground: Cell::new(false),
            resume_chat: Cell::new(false),
            refreshing: Cell::new(None),
            page: Cell::new(Page::Home),
        });
        view.set_native_focus_commits_preedit(cfg!(target_os = "android"));
        let weak = Rc::downgrade(&owner);
        view.on_manage_sessions(move || {
            if let Some(owner) = weak.upgrade() {
                owner.manage_sessions();
            }
        });
        let weak = Rc::downgrade(&owner);
        view.on_toggle_session(move |id, shown| {
            if let Some(owner) = weak.upgrade() {
                owner.toggle_session(&id, shown);
            }
        });
        let weak = Rc::downgrade(&owner);
        view.on_open_session(move |id, workspace| {
            if let Some(owner) = weak.upgrade() {
                owner.open_session(&id, workspace);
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

    /// Start an explicit browse. Load and freeze the endpoint, pin and user identity
    /// off-thread for this navigation only. No session is created or resumed.
    pub fn connect(
        self: &Rc<Self>,
        load: impl FnOnce() -> Result<EndpointRequest> + Send + 'static,
    ) {
        if self.page.get() != Page::Manage || self.view.get_active() || !self.view.get_can_connect()
        {
            return;
        }
        self.set_loading(Page::FindingSessions, "Reading sessions…");
        let weak = Rc::downgrade(self);
        let started = self.runtime.borrow_mut().sessions(load, move |result| {
            let Some(owner) = weak.upgrade() else { return };
            match result {
                Ok((endpoint, sessions)) => {
                    owner
                        .view
                        .set_catalog_sessions(session_cards(&endpoint, &sessions));
                    owner
                        .view
                        .set_attachment_flags(rows(std::iter::repeat_n(false, sessions.len())));
                    owner.view.set_shown_sessions(rows(std::iter::empty()));
                    owner.view.set_catalog_summaries(rows(std::iter::repeat_n(
                        CatalogOverview::default(),
                        sessions.len(),
                    )));
                    owner.catalog.replace(Some(Catalog {
                        endpoint,
                        sessions,
                        visits: VecDeque::new(),
                        panes: None,
                        workspace: None,
                        chat: Chat::default(),
                        retained_chat: None,
                        composer: Composer::default(),
                    }));
                    owner.view.set_message("".into());
                    owner.show(Page::Manage);
                }
                Err(error) => owner.fail(error),
            }
        });
        if let Err(error) = started {
            self.fail(error);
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
            Page::FindingSessions => self.disconnect(),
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

    /// End the foreground visit on actual background or surface loss.
    /// An already disconnected window keeps its current navigation route.
    pub fn suspend(&self) {
        if self.view.get_active() || self.catalog.borrow().is_some() {
            self.disconnect();
        } else {
            self.view.set_profile_open(false);
        }
    }

    /// Cancel any lookup/watch, clear private labels and cached targets, and require
    /// another explicit Connect before any further network activity.
    pub fn disconnect(&self) {
        let notice = self.pane_retirement_notice();
        self.runtime.borrow_mut().pause();
        self.reset();
        self.pane_message("Disconnected".into(), notice);
    }

    /// Cancel and join the shared SSH worker after the event loop exits.
    /// A running UI should call [`Self::disconnect`] instead.
    pub fn shutdown(self) -> Result<()> {
        self.runtime.into_inner().shutdown()
    }

    fn reset(&self) {
        self.clear_reader();
        self.refreshing.set(None);
        self.view.set_profile_open(false);
        self.catalog.take();
        self.view.set_shown_sessions(Default::default());
        self.view.set_catalog_sessions(Default::default());
        self.clear_overview();
        self.view.set_catalog_summaries(Default::default());
        self.view.set_catalog_status("".into());
        self.view.set_attachment_flags(Default::default());
        self.view.set_active(false);
        self.show(Page::Manage);
    }

    fn fail(&self, error: anyhow::Error) {
        self.reset();
        self.view
            .set_message(slint::format!("Connection ended: {error:#}"));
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
            Page::Manage | Page::FindingSessions => CatalogRoute::Manage,
            Page::FindingPanes => CatalogRoute::OpeningSession,
            Page::Workspaces | Page::LoadingChannels | Page::History => CatalogRoute::Workspaces,
            Page::Watching | Page::PausedPane => CatalogRoute::Pane,
        });
    }

    fn set_loading(&self, page: Page, message: &str) {
        self.view.set_active(true);
        self.view.set_message(message.into());
        self.show(page);
    }

    fn manage_sessions(self: &Rc<Self>) {
        if self.page.get() != Page::Home || !self.view.get_can_connect() {
            return;
        }
        self.show(Page::Manage);
        let endpoint = self.catalog.borrow().as_ref().map(|c| c.endpoint.clone());
        let Some(endpoint) = endpoint else { return };
        self.refreshing.set(Some(Refresh::Sessions));
        self.view.set_catalog_status("Refreshing sessions…".into());
        let weak = Rc::downgrade(self);
        let started = self
            .runtime
            .borrow_mut()
            .refresh_sessions(endpoint, move |result| {
                if let Some(owner) = weak.upgrade() {
                    owner.refreshing.set(None);
                    match result {
                        Ok(sessions) => owner.apply_sessions(sessions),
                        Err(error) => owner.catalog_failed(error),
                    }
                }
            });
        if let Err(error) = started {
            self.refreshing.set(None);
            self.catalog_failed(error);
        }
    }

    fn apply_sessions(&self, sessions: Vec<SessionEntry>) {
        self.view.set_catalog_status("".into());
        let mut borrowed = self.catalog.borrow_mut();
        let Some(c) = borrowed.as_mut() else { return };
        if c.sessions == sessions {
            return;
        }
        let indices: HashMap<_, _> = sessions
            .iter()
            .enumerate()
            .map(|(index, session)| (session.session_id.as_str(), index))
            .collect();
        c.composer.reconcile_sessions(|session, daemon| {
            indices
                .get(session)
                .is_some_and(|&index| sessions[index].daemon_id.as_deref() == Some(daemon))
        });
        let mut attached = vec![false; sessions.len()];
        let shown = self.view.get_shown_sessions();
        let shown = rows(shown.iter().filter_map(|index| {
            let old = &c.sessions[index as usize];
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
        c.visits.retain(|visit| still_known(&visit.panes));
        if c.panes.as_ref().is_some_and(|panes| !still_known(panes)) {
            c.select_panes(None);
            self.clear_overview();
        }
        let mut summaries = vec![CatalogOverview::default(); sessions.len()];
        for visit in &c.visits {
            let index = indices[visit.panes.session.session_id.as_str()];
            summaries[index] = visit.overview.clone();
        }
        self.view
            .set_catalog_sessions(session_cards(&c.endpoint, &sessions));
        self.view
            .set_attachment_flags(ModelRc::new(VecModel::from(attached)));
        self.view
            .set_catalog_summaries(ModelRc::new(VecModel::from(summaries)));
        self.view.set_shown_sessions(shown);
        c.sessions = sessions;
    }

    fn cancel_refresh(&self) {
        let status = match self.refreshing.take() {
            Some(Refresh::Sessions) => "Showing cached sessions",
            Some(Refresh::Workspaces) => "Showing cached workspaces",
            None => return,
        };
        self.view.set_catalog_status(status.into());
    }

    fn catalog_failed(&self, error: anyhow::Error) {
        if error.is::<AuthorityChanged>() {
            self.disconnect();
            self.view
                .set_message(slint::format!("Connection authority changed: {error:#}"));
            return;
        }
        match self.page.get() {
            Page::Manage => self
                .view
                .set_catalog_status("Couldn't refresh sessions · Showing cached results".into()),
            Page::Workspaces => self
                .view
                .set_catalog_status("Couldn't refresh workspaces · Showing cached results".into()),
            Page::FindingPanes => self
                .view
                .set_message(slint::format!("Couldn't read workspaces: {error:#}")),
            _ => (),
        }
    }

    fn toggle_session(&self, id: &str, shown: bool) {
        if self.page.get() != Page::Manage || !self.view.get_can_connect() {
            return;
        }
        let mut borrowed = self.catalog.borrow_mut();
        let Some(c) = borrowed.as_mut() else { return };
        let Some(index) = c
            .sessions
            .iter()
            .position(|s| s.running && s.session_id == id)
        else {
            return;
        };
        let flags = self.view.get_attachment_flags();
        if flags.row_data(index) == Some(shown) {
            return;
        }
        let attached = self.view.get_shown_sessions();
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
        }
        flags.set_row_data(index, shown);
        if !shown {
            if let Some(visit) = c.visit_index(id) {
                c.visits.remove(visit);
                self.view
                    .get_catalog_summaries()
                    .set_row_data(index, CatalogOverview::default());
            }
            if c.panes.as_ref().is_some_and(|p| p.session.session_id == id) {
                c.select_panes(None);
                self.clear_overview();
            }
        }
    }

    fn open_session(self: &Rc<Self>, id: &str, workspace: SharedString) {
        if self.page.get() != Page::Home || !self.view.get_can_connect() {
            return;
        }
        let flags = self.view.get_attachment_flags();
        let mut borrowed = self.catalog.borrow_mut();
        let Some(c) = borrowed.as_mut() else { return };
        let Some((_, selected)) = c.sessions.iter().enumerate().find(|(index, session)| {
            session.running && session.session_id == id && flags.row_data(*index) == Some(true)
        }) else {
            return;
        };
        let selected = selected.clone();
        let endpoint = c.endpoint.clone();
        let previous = c.visit_index(id).and_then(|index| c.visits.remove(index));
        let warm = previous.as_ref().map(|visit| {
            let panes = visit.panes.clone();
            if !c.panes.as_ref().is_some_and(|p| Arc::ptr_eq(p, &panes)) {
                self.publish_overview(visit);
            }
            self.view.set_workspace_scroll(visit.scroll);
            panes
        });
        c.select_panes(warm.clone());
        if let Some(visit) = previous {
            c.visits.push_front(visit);
        }
        drop(borrowed);

        self.view.set_locate_workspace("".into());
        let requested_cached = if warm.is_some() {
            self.refreshing.set(Some(Refresh::Workspaces));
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
                if let Some(owner) = weak.upgrade() {
                    owner.refreshing.set(None);
                    match result {
                        Ok(panes) => owner.apply_workspaces(panes, workspace, requested_cached),
                        Err(error) => owner.catalog_failed(error),
                    }
                }
            });
        if let Err(error) = started {
            self.refreshing.set(None);
            self.catalog_failed(error);
        }
    }

    fn apply_workspaces(
        &self,
        panes: PaneCatalog,
        requested: SharedString,
        requested_cached: bool,
    ) {
        let mut borrowed = self.catalog.borrow_mut();
        let Some(c) = borrowed.as_mut() else { return };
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
            let summaries = self.view.get_catalog_summaries();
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
        let borrowed = self.catalog.borrow();
        let Some(visit) = borrowed.as_ref().and_then(|c| c.visits.front()) else {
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
            .catalog
            .borrow_mut()
            .as_mut()
            .and_then(|c| c.visits.front_mut())
        {
            visit.scroll = self.view.get_workspace_scroll();
        }
    }

    fn select_workspace(&self, id: &str) -> bool {
        if self.page.get() != Page::Workspaces || !self.view.get_can_connect() {
            return false;
        }
        let mut borrowed = self.catalog.borrow_mut();
        let Some(c) = borrowed.as_mut() else {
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
        if self.refreshing.get().is_some() {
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
        let catalog = self.catalog.borrow();
        let catalog = catalog.as_ref()?;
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
            .catalog
            .borrow()
            .as_ref()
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
                let Some(owner) = weak.upgrade() else { return };
                let notice = owner.view.get_terminal_input_status();
                let message = match result {
                    Err(error) if error.is::<AuthorityChanged>() => {
                        owner.reset();
                        owner.pane_message(slint::format!("Connection ended: {error:#}"), &notice);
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
                if self.refreshing.take().is_some() {
                    self.runtime.borrow_mut().pause();
                }
                self.view.set_catalog_status("".into());
                self.show(Page::Home);
            }
            Page::FindingSessions => {
                self.disconnect();
                self.show(Page::Home);
            }
            Page::FindingPanes => {
                self.runtime.borrow_mut().pause();
                self.view.set_message("".into());
                self.show(Page::Home);
            }
            Page::Workspaces => {
                self.save_workspace_scroll();
                if self.refreshing.take().is_some() {
                    self.runtime.borrow_mut().pause();
                }
                self.view.set_locate_workspace("".into());
                self.view.set_catalog_status("".into());
                self.view.set_message("".into());
                self.show(Page::Home);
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
}
