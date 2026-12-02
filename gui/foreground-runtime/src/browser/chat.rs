use super::{CatalogItem, Page, PaneBrowser};
use bkpr_foreground_transport::{
    ChannelPage, HistoryBound, list_workspace_channels, read_channel_history,
};
use bkpr_mobile_preview::ChatRow;
use slint::{ModelRc, VecModel};
use std::{rc::Rc, sync::Arc, time::Duration};

#[derive(Default)]
pub(super) struct Chat {
    channels: Option<Arc<ChannelPage>>,
    first: bool,
    selected: Option<usize>,
    older: Option<u64>,
    newer: Option<u64>,
}

impl PaneBrowser {
    pub(super) fn bind_chat(owner: &Rc<Self>) {
        let weak = Rc::downgrade(owner);
        owner.view.on_catalog_action(move || {
            if let Some(owner) = weak.upgrade()
                && owner.view.get_can_connect()
            {
                match owner.page.get() {
                    Page::Panes => owner.load_channels(true),
                    Page::Channels => owner.load_channels(false),
                    _ => (),
                }
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_read_page(move |direction| {
            if let Some(owner) = weak.upgrade()
                && owner.view.get_can_connect()
                && !owner.view.get_chat_busy()
                && owner.page.get() == Page::History
            {
                owner.load_history(direction);
            }
        });
    }

    pub(super) fn clear_reader(&self) {
        self.view.set_reading_chat(false);
        self.view.set_chat_rows(Default::default());
        self.view.set_chat_busy(false);
        self.view.set_chat_error("".into());
        self.view.set_chat_name("".into());
        self.view.set_chat_session("".into());
        self.view.set_chat_workspace("".into());
        self.view.set_chat_older(false);
        self.view.set_chat_newer(false);
    }

    fn load_channels(self: &Rc<Self>, from_start: bool) {
        let selected = self.catalog.borrow().as_ref().and_then(|c| {
            let after = if from_start {
                None
            } else {
                c.chat.channels.as_ref()?.next_after.clone()
            };
            Some((c.endpoint.clone(), c.panes.clone()?, c.workspace?, after))
        });
        let Some((e, panes, workspace, after)) = selected else {
            return;
        };
        let first = after.is_none();
        self.set_loading(Page::LoadingChannels, "Reading workspace channels…");
        let weak = Rc::downgrade(self);
        let result = self.runtime.borrow_mut().lookup(
            move || async move {
                list_workspace_channels(
                    &e.config,
                    &e.pin,
                    &e.identity,
                    &panes.session,
                    &panes.workspaces[workspace].workspace_id,
                    after,
                    Duration::from_secs(30),
                )
                .await
            },
            move |result| {
                let Some(owner) = weak.upgrade() else { return };
                match result {
                    Ok(channels) => {
                        if let Some(c) = owner.catalog.borrow_mut().as_mut() {
                            c.chat = Chat {
                                channels: Some(Arc::new(channels)),
                                first,
                                ..Default::default()
                            };
                        }
                        owner.show_channels();
                    }
                    Err(error) => owner.fail(error),
                }
            },
        );
        if let Err(error) = result {
            self.fail(error);
        }
    }

    pub(super) fn show_channels(&self) {
        let borrowed = self.catalog.borrow();
        let Some(c) = borrowed.as_ref() else { return };
        let Some(page) = c.chat.channels.as_ref() else {
            return;
        };
        self.list(
            Page::Channels,
            "Workspace chat",
            "No accessible channels on this page.",
            page.channels.iter().map(|channel| CatalogItem {
                id: channel.id.as_ref().into(),
                title: channel.name.as_str().into(),
                selectable: true,
                detail: if channel.direct {
                    "Direct thread · Read history"
                } else {
                    "Read history"
                }
                .into(),
            }),
        );
        self.view.set_catalog_action_label(
            if page.next_after.is_some() {
                "More channels"
            } else if !c.chat.first {
                "First channels"
            } else {
                ""
            }
            .into(),
        );
    }

    pub(super) fn open_channel(self: &Rc<Self>, id: &str) {
        {
            let mut borrowed = self.catalog.borrow_mut();
            let Some(c) = borrowed.as_mut() else { return };
            let Some(page) = c.chat.channels.as_ref() else {
                return;
            };
            let Some((index, selected)) = page
                .channels
                .iter()
                .enumerate()
                .find(|(_, ch)| ch.id.as_ref() == id)
            else {
                return;
            };
            let Some(panes) = c.panes.as_ref() else {
                return;
            };
            let Some(workspace) = c.workspace.and_then(|i| panes.workspaces.get(i)) else {
                return;
            };
            self.view
                .set_chat_session(panes.session.name.as_str().into());
            self.view
                .set_chat_workspace(workspace.workspace_name.as_str().into());
            self.view.set_chat_name(selected.name.as_str().into());
            c.chat.selected = Some(index);
            c.chat.older = None;
            c.chat.newer = None;
        }
        self.set_loading(Page::History, "Reading channel history…");
        self.view.set_reading_chat(true);
        self.load_history(0);
    }

    fn load_history(self: &Rc<Self>, direction: i32) {
        let selected = self.catalog.borrow().as_ref().and_then(|c| {
            let bound = match direction {
                -1 => HistoryBound::Before(c.chat.older?),
                0 => HistoryBound::Latest,
                1 => HistoryBound::After(c.chat.newer?),
                _ => return None,
            };
            Some((
                c.endpoint.clone(),
                c.panes.clone()?,
                c.chat.channels.clone()?,
                c.chat.selected?,
                bound,
            ))
        });
        let Some((e, panes, channels, i, bound)) = selected else {
            return;
        };
        self.view.set_chat_busy(true);
        self.view.set_chat_error("".into());
        let weak = Rc::downgrade(self);
        let result = self.runtime.borrow_mut().lookup(
            move || async move {
                read_channel_history(
                    &e.config,
                    &e.pin,
                    &e.identity,
                    &panes.session,
                    &channels.channels[i],
                    bound,
                    Duration::from_secs(30),
                )
                .await
            },
            move |result| {
                let Some(owner) = weak.upgrade() else { return };
                owner.view.set_chat_busy(false);
                match result {
                    Ok(page) => {
                        if let Some(c) = owner.catalog.borrow_mut().as_mut() {
                            c.chat.older = page.next_before;
                            c.chat.newer = page.next_after;
                        }
                        owner.view.set_chat_older(page.next_before.is_some());
                        owner.view.set_chat_newer(page.next_after.is_some());
                        owner.view.set_chat_rows(ModelRc::new(VecModel::from(
                            page.messages
                                .into_iter()
                                .map(|m| ChatRow {
                                    author: m.author.into(),
                                    body: m.text.into(),
                                    attachments: m.attachments.join(", ").into(),
                                })
                                .collect::<Vec<_>>(),
                        )));
                    }
                    Err(error) => owner
                        .view
                        .set_chat_error(slint::format!("History unavailable: {error:#}")),
                }
            },
        );
        if let Err(error) = result {
            self.view.set_chat_busy(false);
            self.view
                .set_chat_error(slint::format!("History unavailable: {error:#}"));
        }
    }
}
