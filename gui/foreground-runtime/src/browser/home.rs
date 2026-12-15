use super::{Catalog, Page, PaneBrowser, matches_session, rows};
use crate::{EndpointRequest, FiniteWork, PaneCatalog, SessionEntry, SessionRefused, read_panes};
use bkpr_mobile_preview::{SessionSummary, SessionWorkspace, SummaryStatus};
use slint::{Model, SharedString};
use std::{rc::Rc, sync::Arc};

impl Catalog {
    pub(super) fn remember_summary(&self, panes: &PaneCatalog) {
        if let Some(index) = self.session_index(&panes.session.session_id)
            && self.row.attachment_flags.row_data(index) == Some(true)
            && matches_session(panes, &self.sessions[index])
        {
            self.row.summaries.set_row_data(
                index,
                SessionSummary {
                    status: SummaryStatus::Ready,
                    workspaces: rows(panes.workspaces.iter().map(|workspace| SessionWorkspace {
                        id: workspace.workspace_id.as_str().into(),
                        name: workspace.workspace_name.as_str().into(),
                        pane_count: workspace.panes.len() as i32,
                    })),
                    ..Default::default()
                },
            );
        }
    }

    pub(super) fn unavailable_summary(&self, session_id: &str, notice: SharedString) {
        let Some(index) = self.session_index(session_id) else {
            return;
        };
        self.row.summaries.set_row_data(
            index,
            SessionSummary {
                status: SummaryStatus::Unavailable,
                notice,
                ..SessionSummary::default()
            },
        );
    }
}

impl PaneBrowser {
    pub(super) fn load_home_summaries(self: &Rc<Self>) {
        if !self.view.get_can_connect()
            || self.page.get() != Page::Home
            || self.home_target.borrow().is_some()
        {
            return;
        }
        let next = self.remotes.borrow().connected.iter().find_map(|catalog| {
            catalog.row.shown.iter().find_map(|index| {
                let index = index as usize;
                (catalog.row.summaries.row_data(index)?.status == SummaryStatus::Pending).then(
                    || {
                        (
                            catalog.row.id.clone(),
                            catalog.endpoint.clone(),
                            catalog.sessions[index].clone(),
                        )
                    },
                )
            })
        });
        let Some((host, endpoint, session)) = next else {
            return;
        };
        self.home_target.replace(Some(host.clone()));
        let weak = Rc::downgrade(self);
        let started = FiniteWork::start(
            &mut self.home_lookup.borrow_mut(),
            {
                let endpoint = endpoint.clone();
                let session = session.clone();
                move || async move { read_panes(&endpoint, &session, None).await }
            },
            {
                let host = host.clone();
                let endpoint = endpoint.clone();
                let session = session.clone();
                move |result| {
                    if let Some(owner) = weak.upgrade() {
                        owner.complete_home_summary(&host, &endpoint, &session, result);
                        owner.load_home_summaries();
                    }
                }
            },
        );
        if let Err(error) = started {
            self.complete_home_summary(&host, &endpoint, &session, Err(error));
        }
    }

    pub(super) fn complete_home_summary(
        &self,
        host: &str,
        endpoint: &Arc<EndpointRequest>,
        session: &SessionEntry,
        result: anyhow::Result<PaneCatalog>,
    ) {
        if self.home_target.take().as_deref() != Some(host)
            || self.page.get() != Page::Home
            || !self.view.get_can_connect()
        {
            return;
        }
        let remotes = self.remotes.borrow();
        let Some(catalog) = remotes
            .get(host)
            .filter(|catalog| Arc::ptr_eq(&catalog.endpoint, endpoint))
        else {
            return;
        };
        if catalog.attached_session(&session.session_id) != Some(session) {
            return;
        }
        match result {
            Ok(panes) => catalog.remember_summary(&panes),
            Err(error) => {
                let notice = error
                    .downcast_ref::<SessionRefused>()
                    .map_or_else(SharedString::default, |refused| refused.to_string().into());
                catalog.unavailable_summary(&session.session_id, notice);
            }
        }
    }

    pub(super) fn cancel_home_lookup(&self) {
        self.home_target.take();
        FiniteWork::cancel(&mut self.home_lookup.borrow_mut());
    }
}
