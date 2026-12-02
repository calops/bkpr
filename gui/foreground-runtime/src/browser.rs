//! Foreground-only navigation of an authenticated SSH endpoint.

use super::{EndpointRequest, ForegroundRuntime, PaneCatalog, PaneRequest, SessionEntry};
use anyhow::Result;
use bkpr_mobile_preview::{CatalogItem, ForegroundPane};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Idle,
    FindingSessions,
    Sessions,
    FindingPanes,
    Panes,
    Watching,
}

struct Catalog {
    endpoint: Arc<EndpointRequest>,
    sessions: Vec<SessionEntry>,
    panes: Option<PaneCatalog>,
}

/// Live session and pane chooser for one foreground Slint window. Selections carry
/// opaque backend IDs; labels and row positions never identify an attachment.
/// The host must call `disconnect` when the window is no longer eligible.
pub struct PaneBrowser {
    view: ForegroundPane,
    runtime: RefCell<ForegroundRuntime>,
    catalog: RefCell<Option<Catalog>>,
    page: Cell<Page>,
}

impl PaneBrowser {
    /// Bind navigation and row selection without loading credentials or opening SSH.
    pub fn bind(view: &ForegroundPane) -> Result<Rc<Self>> {
        let owner = Rc::new(Self {
            view: view.clone_strong(),
            runtime: RefCell::new(ForegroundRuntime::new(view)?),
            catalog: RefCell::new(None),
            page: Cell::new(Page::Idle),
        });
        let weak = Rc::downgrade(&owner);
        view.on_choose_item(move |id| {
            if let Some(owner) = weak.upgrade() {
                owner.choose(&id);
            }
        });
        let weak = Rc::downgrade(&owner);
        view.on_navigate_back(move || {
            if let Some(owner) = weak.upgrade() {
                owner.back();
            }
        });
        Ok(owner)
    }

    /// Start an explicit browse. Load and freeze the endpoint, pin and user identity
    /// off-thread for this navigation only. No session is created or resumed.
    pub fn connect(
        self: &Rc<Self>,
        load: impl FnOnce() -> Result<EndpointRequest> + Send + 'static,
    ) {
        self.disconnect();
        self.set_loading(Page::FindingSessions, "Reading sessions…");
        let weak = Rc::downgrade(self);
        let started = self.runtime.borrow_mut().sessions(load, move |result| {
            let Some(owner) = weak.upgrade() else { return };
            match result {
                Ok((endpoint, sessions)) => {
                    owner.catalog.replace(Some(Catalog {
                        endpoint,
                        sessions,
                        panes: None,
                    }));
                    owner.show_sessions();
                }
                Err(error) => owner.fail(error),
            }
        });
        if let Err(error) = started {
            self.fail(error);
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
        self.catalog.take();
        self.page.set(Page::Idle);
        self.view.set_active(false);
        self.view.set_catalog_items(Default::default());
        self.view.set_catalog_heading("".into());
    }

    fn fail(&self, error: anyhow::Error) {
        self.reset();
        self.view
            .set_message(slint::format!("Connection ended: {error:#}"));
    }

    fn set_loading(&self, page: Page, message: &str) {
        self.page.set(page);
        self.view.set_catalog_items(Default::default());
        self.view.set_catalog_heading("".into());
        self.view.set_active(true);
        self.view.set_message(message.into());
    }

    fn list(
        &self,
        page: Page,
        heading: &str,
        empty: &str,
        items: impl Iterator<Item = CatalogItem>,
    ) {
        self.page.set(page);
        self.view
            .set_catalog_items(ModelRc::new(VecModel::from(items.collect::<Vec<_>>())));
        self.view.set_catalog_heading(heading.into());
        self.view.set_message(empty.into());
    }

    fn show_sessions(&self) {
        if let Some(catalog) = self.catalog.borrow().as_ref() {
            self.list(
                Page::Sessions,
                "Sessions",
                "No sessions on this host.",
                catalog.sessions.iter().map(|s| CatalogItem {
                    id: s.session_id.as_str().into(),
                    title: s.name.as_str().into(),
                    selectable: s.running,
                    detail: if s.running { "Running" } else { "Stopped" }.into(),
                }),
            );
        }
    }

    fn show_panes(&self) {
        if let Some(catalog) = self
            .catalog
            .borrow()
            .as_ref()
            .and_then(|c| c.panes.as_ref())
        {
            self.list(
                Page::Panes,
                &catalog.session.name,
                "No running panes in this session.",
                catalog.panes.iter().map(|p| CatalogItem {
                    id: p.pane_id.as_str().into(),
                    title: p.title.as_str().into(),
                    selectable: true,
                    detail: slint::format!("{} › {}", p.workspace_name, p.window_name),
                }),
            );
        }
    }

    fn choose(self: &Rc<Self>, id: &str) {
        if !self.view.get_can_connect() {
            return;
        }
        let weak = Rc::downgrade(self);
        let started = match self.page.get() {
            Page::Sessions => {
                let selected = self.catalog.borrow().as_ref().and_then(|c| {
                    c.sessions
                        .iter()
                        .find(|s| s.running && s.session_id == id)
                        .map(|s| (c.endpoint.clone(), s.clone()))
                });
                let Some((endpoint, selected)) = selected else {
                    return;
                };
                self.set_loading(Page::FindingPanes, "Reading panes…");
                self.runtime
                    .borrow_mut()
                    .panes(endpoint, selected, move |result| {
                        let Some(owner) = weak.upgrade() else { return };
                        match result {
                            Ok(panes) => {
                                if let Some(c) = owner.catalog.borrow_mut().as_mut() {
                                    c.panes = Some(panes);
                                }
                                owner.show_panes();
                            }
                            Err(error) => owner.fail(error),
                        }
                    })
            }
            Page::Panes => {
                let selected = self.catalog.borrow().as_ref().and_then(|c| {
                    let panes = c.panes.as_ref()?;
                    let pane = panes.panes.iter().find(|p| p.pane_id == id)?;
                    Some(PaneRequest {
                        endpoint: c.endpoint.clone(),
                        session: panes.session.clone().into(),
                        pane: pane.pane_id.clone(),
                    })
                });
                let Some(pane) = selected else { return };
                self.set_loading(Page::Watching, "Opening pane…");
                self.runtime.borrow_mut().attach(
                    move || Ok(pane),
                    move |result| {
                        let Some(owner) = weak.upgrade() else { return };
                        match result {
                            Err(error) => owner.fail(error),
                            Ok(()) => {
                                owner.reset();
                                owner.view.set_message("Pane closed".into());
                            }
                        }
                    },
                )
            }
            _ => return,
        };
        if let Err(error) = started {
            self.fail(error);
        }
    }

    fn back(&self) {
        self.runtime.borrow_mut().pause();
        match self.page.get() {
            Page::Watching => self.show_panes(),
            Page::Panes | Page::FindingPanes => self.show_sessions(),
            _ => {
                self.reset();
                self.view.set_message("Disconnected".into());
            }
        }
    }
}
