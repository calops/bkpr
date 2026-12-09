use super::{Catalog, Page, PaneBrowser, matches_session, rows};
use crate::{EndpointRequest, FiniteWork, PaneCatalog, SessionEntry, read_panes};
use bkpr_mobile_preview::{SessionSummary, SessionWorkspace, SummaryStatus};
use slint::Model;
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
                    ..SessionSummary::default()
                },
            );
        }
    }

    pub(super) fn refuse_session(&mut self, id: &str, diagnostic: slint::SharedString) {
        if let Some(visit) = self.visit_index(id) {
            self.visits.remove(visit);
        }
        if self
            .panes
            .as_ref()
            .is_some_and(|panes| panes.session.session_id == id)
        {
            self.select_panes(None);
        }
        self.mark_summary_unavailable(id, diagnostic);
    }

    fn mark_summary_unavailable(&self, id: &str, diagnostic: slint::SharedString) {
        if let Some(index) = self.session_index(id) {
            self.row.summaries.set_row_data(
                index,
                SessionSummary {
                    status: SummaryStatus::Unavailable,
                    diagnostic,
                    ..SessionSummary::default()
                },
            );
        }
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
        self: &Rc<Self>,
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
        let mut remotes = self.remotes.borrow_mut();
        let Some(catalog) = remotes
            .get_mut(host)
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
                if let Some(refusal) = error.downcast_ref::<super::SessionRefused>() {
                    catalog.refuse_session(&session.session_id, refusal.diagnostic.as_str().into());
                    return;
                }
                if error.is::<super::AuthorityChanged>() {
                    drop(remotes);
                    self.host_failed(
                        host,
                        slint::format!("Could not read workspaces: {error:#}"),
                        true,
                    );
                    return;
                }
                catalog.mark_summary_unavailable(&session.session_id, slint::format!("{error:#}"));
            }
        }
    }

    pub(super) fn cancel_home_lookup(&self) {
        self.home_target.take();
        FiniteWork::cancel(&mut self.home_lookup.borrow_mut());
    }
}
