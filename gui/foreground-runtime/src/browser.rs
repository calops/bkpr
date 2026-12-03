//! Foreground-only navigation of an authenticated SSH endpoint.

mod chat;
use super::{EndpointRequest, ForegroundRuntime, PaneCatalog, PaneRequest, SessionEntry};
use anyhow::Result;
use bkpr_mobile_preview::{
    CatalogOverview, CatalogRoute, CatalogSessions, ForegroundPane, PaneFixture, RemoteHost,
    SessionFixture, WorkspaceFixture,
};
use chat::{Chat, RetainedChat};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::{
    cell::{Cell, RefCell},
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

struct Catalog {
    endpoint: Arc<EndpointRequest>,
    sessions: Vec<SessionEntry>,
    panes: Option<Arc<PaneCatalog>>,
    workspace: Option<usize>,
    chat: Chat,
    retained_chat: Option<RetainedChat>,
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
        session_id: panes.session.session_id.as_str().into(),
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
    resume_chat: Cell<bool>,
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
            resume_chat: Cell::new(false),
            page: Cell::new(Page::Home),
        });
        let weak = Rc::downgrade(&owner);
        view.on_manage_sessions(move || {
            if let Some(owner) = weak.upgrade()
                && owner.page.get() == Page::Home
                && owner.view.get_can_connect()
            {
                owner.show(Page::Manage);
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
        view.on_resume_pane(move || {
            if let Some(owner) = weak.upgrade() {
                owner.resume_pane();
            }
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
                    owner.catalog.replace(Some(Catalog {
                        endpoint,
                        sessions,
                        panes: None,
                        workspace: None,
                        chat: Chat::default(),
                        retained_chat: None,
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

    /// Cancel I/O when the current surface temporarily loses focus. Only a
    /// previously selected chat is eligible for automatic foreground resync.
    pub fn pause_focus(&self) {
        if self.pause_pane_focus() {
            return;
        }
        self.runtime.borrow_mut().pause();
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
        self.runtime.borrow_mut().pause();
        self.reset();
        self.view.set_message("Disconnected".into());
    }

    /// Cancel and join the shared SSH worker after the event loop exits.
    /// A running UI should call [`Self::disconnect`] instead.
    pub fn shutdown(self) -> Result<()> {
        self.runtime.into_inner().shutdown()
    }

    fn reset(&self) {
        self.clear_reader();
        self.view.set_profile_open(false);
        self.catalog.take();
        self.view.set_shown_sessions(Default::default());
        self.view.set_catalog_sessions(Default::default());
        self.view.set_catalog_overview(Default::default());
        self.view.set_attachment_flags(Default::default());
        self.view.set_expand_workspace("".into());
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
        if !shown && c.panes.as_ref().is_some_and(|p| p.session.session_id == id) {
            c.panes = None;
            c.workspace = None;
            c.chat = Chat::default();
            c.retained_chat = None;
            self.view.set_catalog_overview(Default::default());
            self.view.set_expand_workspace("".into());
        }
    }

    fn open_session(self: &Rc<Self>, id: &str, workspace: SharedString) {
        if self.page.get() != Page::Home || !self.view.get_can_connect() {
            return;
        }
        let flags = self.view.get_attachment_flags();
        let selected = self.catalog.borrow().as_ref().and_then(|c| {
            c.sessions
                .iter()
                .enumerate()
                .find(|(index, s)| {
                    s.running && s.session_id == id && flags.row_data(*index) == Some(true)
                })
                .map(|(_, s)| (c.endpoint.clone(), s.clone()))
        });
        let Some((endpoint, selected)) = selected else {
            return;
        };
        self.set_loading(Page::FindingPanes, "Reading workspaces…");
        let weak = Rc::downgrade(self);
        let started = self
            .runtime
            .borrow_mut()
            .panes(endpoint, selected, move |result| {
                let Some(owner) = weak.upgrade() else { return };
                match result {
                    Ok(panes) => {
                        let exists = workspace.is_empty()
                            || panes
                                .workspaces
                                .iter()
                                .any(|w| w.workspace_id == workspace.as_str());
                        owner
                            .view
                            .set_expand_workspace(if exists { workspace } else { "".into() });
                        owner.view.set_catalog_overview(workspace_cards(&panes));
                        if let Some(c) = owner.catalog.borrow_mut().as_mut() {
                            if c.panes.as_ref().map(|previous| &previous.session)
                                != Some(&panes.session)
                                || c.retained_chat.as_ref().is_some_and(|chat| {
                                    !panes
                                        .workspaces
                                        .iter()
                                        .any(|workspace| workspace.workspace_id == chat.workspace())
                                })
                            {
                                c.retained_chat = None;
                            }
                            c.panes = Some(Arc::new(panes));
                            c.workspace = None;
                            c.chat = Chat::default();
                        }
                        owner.view.set_message(if exists {
                            "".into()
                        } else {
                            "That workspace is no longer available.".into()
                        });
                        owner.show(Page::Workspaces);
                    }
                    Err(error) => owner.fail(error),
                }
            });
        if let Err(error) = started {
            self.fail(error);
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
        true
    }

    fn open_pane(self: &Rc<Self>, workspace: &str, id: SharedString) {
        if !self.select_workspace(workspace) {
            return;
        }
        let Some(pane) = self.pane_request(id.as_str()) else {
            return;
        };
        self.selected_pane.replace(Some(id));
        self.watch_pane(pane);
    }

    fn pane_request(&self, id: &str) -> Option<PaneRequest> {
        let catalog = self.catalog.borrow();
        let catalog = catalog.as_ref()?;
        let panes = catalog.panes.as_ref()?;
        let pane = panes
            .workspaces
            .get(catalog.workspace?)?
            .panes
            .iter()
            .find(|pane| pane.pane_id == id)?;
        Some(PaneRequest {
            endpoint: catalog.endpoint.clone(),
            session: panes.session.clone().into(),
            pane: pane.pane_id.clone(),
        })
    }

    fn pause_pane_focus(&self) -> bool {
        match self.page.get() {
            Page::Watching => {
                self.runtime.borrow_mut().pause();
                self.view.set_message("Pane watching paused.".into());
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
        if let Some(pane) = pane {
            self.watch_pane(pane);
        }
    }

    fn watch_pane(self: &Rc<Self>, pane: PaneRequest) {
        self.set_loading(Page::Watching, "Opening pane…");
        let weak = Rc::downgrade(self);
        let started = self.runtime.borrow_mut().attach(
            move || Ok(pane),
            move |result| {
                let Some(owner) = weak.upgrade() else { return };
                match result {
                    Err(error) => owner.fail(error),
                    Ok(()) => {
                        owner.reset();
                        owner.view.set_message("Pane closed.".into());
                    }
                }
            },
        );
        if let Err(error) = started {
            self.fail(error);
        }
    }

    fn back(&self) {
        match self.page.get() {
            Page::Home => (),
            Page::Manage => self.show(Page::Home),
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
                self.view.set_message("".into());
                self.show(Page::Home);
            }
            Page::LoadingChannels | Page::History | Page::Watching | Page::PausedPane => {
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
