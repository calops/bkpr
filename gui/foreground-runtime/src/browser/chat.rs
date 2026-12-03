use super::{Catalog, Page, PaneBrowser};
use bkpr_foreground_transport::{
    ChannelEntry, ChannelPage, ChannelUpdate, HistoryBound, MessageEntry, list_workspace_channels,
    read_channel_history, watch_channel,
};
use bkpr_mobile_preview::{ChannelChoice, ChatPage, ChatRow};
use slint::{Model, ModelRc, VecModel};
use std::{collections::VecDeque, rc::Rc, time::Duration};

const HISTORY_PAGES: usize = 8;
const LIVE_PAGE_ROWS: usize = 64;
const LIVE_PAGE_BYTES: usize = 256 * 1024;
const LOOKUP_DEADLINE: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct Chat {
    channels: Option<Rc<ChannelPage>>,
    first_channels: bool,
    selected: Option<ChannelEntry>,
    history: History,
    watching: bool,
    retry: Option<Retry>,
}

#[derive(Clone, Copy)]
struct Anchor {
    y: f32,
    follows: bool,
}

#[derive(Clone, Copy)]
enum Retry {
    Channels { initial: bool },
    Watch,
    History(i32),
}

pub(super) struct RetainedChat {
    channels: Option<Rc<ChannelPage>>,
    first_channels: bool,
    channel: ChannelEntry,
    history: History,
    anchor: Anchor,
}

impl Catalog {
    fn retain_chat(&mut self, anchor: Anchor) {
        let Some(channel) = self.chat.selected.as_ref() else {
            return;
        };
        if self.chat.history.pages.is_empty() {
            return;
        }
        self.retained_chat = Some(RetainedChat {
            channels: self.chat.channels.clone(),
            first_channels: self.chat.first_channels,
            channel: channel.clone(),
            history: std::mem::take(&mut self.chat.history),
            anchor,
        });
    }

    fn take_retained_chat(
        &mut self,
        matches: impl FnOnce(&ChannelEntry) -> bool,
    ) -> Option<RetainedChat> {
        if self
            .retained_chat
            .as_ref()
            .is_some_and(|c| matches(&c.channel))
        {
            self.retained_chat.take()
        } else {
            None
        }
    }
}

impl RetainedChat {
    fn into_chat(self) -> (Chat, Anchor) {
        (
            Chat {
                channels: self.channels,
                first_channels: self.first_channels,
                selected: Some(self.channel),
                history: self.history,
                ..Chat::default()
            },
            self.anchor,
        )
    }

    pub(super) fn workspace(&self) -> &str {
        &self.channel.workspace_id
    }
}

#[derive(Default)]
struct History {
    pages: VecDeque<Rows>,
    older: Option<u64>,
    newer: bool,
    live_tail: u64,
}

struct Rows {
    first: u64,
    last: u64,
    text_bytes: usize,
    model: Rc<VecModel<ChatRow>>,
}

impl Rows {
    fn new(messages: impl IntoIterator<Item = MessageEntry>) -> Option<Self> {
        let mut messages = messages.into_iter();
        let first = messages.next()?;
        let sequence = first.sequence;
        let (remaining, _) = messages.size_hint();
        let mut rows = Self {
            first: sequence,
            last: sequence,
            text_bytes: 0,
            model: Rc::new(VecModel::from(Vec::with_capacity(remaining + 1))),
        };
        rows.extend(std::iter::once(first).chain(messages));
        Some(rows)
    }

    fn extend(&mut self, messages: impl IntoIterator<Item = MessageEntry>) {
        self.model.extend(messages.into_iter().map(|message| {
            self.last = message.sequence;
            self.text_bytes += message_bytes(&message);
            ChatRow {
                author: message.author.into(),
                body: message.text.into(),
                attachments: message.attachments.join(", ").into(),
            }
        }));
    }

    fn page(&self) -> ChatPage {
        ChatPage {
            rows: self.model.clone().into(),
        }
    }
}

fn message_bytes(message: &MessageEntry) -> usize {
    message.author.len()
        + message.text.len()
        + message
            .attachments
            .iter()
            .map(|label| label.len() + 2)
            .sum::<usize>()
}

#[derive(Debug, PartialEq, Eq)]
enum LiveChange {
    None,
    Page,
    Replace,
}

enum LiveBatch {
    Delta { more: bool },
    Snapshot { older: Option<u64> },
}

impl History {
    fn last(&self) -> u64 {
        self.pages.back().map_or(0, |rows| rows.last)
    }

    fn observe_live(&mut self, messages: &[MessageEntry]) {
        if let Some(message) = messages.last() {
            self.live_tail = self.live_tail.max(message.sequence);
        }
    }

    fn apply_live(
        &mut self,
        messages: Vec<MessageEntry>,
        batch: LiveBatch,
        follows: bool,
    ) -> LiveChange {
        self.observe_live(&messages);
        let last = self.last();
        let start = messages.partition_point(|message| message.sequence <= last);
        let newer = &messages[start..];
        let Some(first) = newer.first() else {
            return LiveChange::None;
        };
        if first.sequence != last.saturating_add(1) {
            if (follows || self.pages.is_empty())
                && let LiveBatch::Snapshot { older } = batch
            {
                self.update(HistoryBound::Latest, messages, older, false);
                return LiveChange::Replace;
            }
            self.newer = true;
            return LiveChange::None;
        }
        let change = if let Some(tail) = self.pages.back_mut()
            && tail.model.row_count() + newer.len() <= LIVE_PAGE_ROWS
            && tail.text_bytes + newer.iter().map(message_bytes).sum::<usize>() <= LIVE_PAGE_BYTES
        {
            tail.extend(messages.into_iter().skip(start));
            LiveChange::None
        } else if self.pages.len() == HISTORY_PAGES && !follows {
            // Keep the whole reading window intact; Newer can cross the gap explicitly.
            self.newer = true;
            return LiveChange::None;
        } else {
            let replace = self.pages.len() == HISTORY_PAGES;
            self.append(Rows::new(messages.into_iter().skip(start)));
            if replace {
                LiveChange::Replace
            } else {
                LiveChange::Page
            }
        };
        self.newer =
            matches!(batch, LiveBatch::Delta { more: true }) || self.last() < self.live_tail;
        change
    }

    fn bound(&self, direction: i32) -> Option<HistoryBound> {
        match direction {
            -1 => self.older.map(HistoryBound::Before),
            1 if self.newer => Some(HistoryBound::After(self.pages.back()?.last)),
            _ => None,
        }
    }

    // Returns whether the viewport needs to compensate for a new leading page.
    fn update(
        &mut self,
        bound: HistoryBound,
        messages: Vec<MessageEntry>,
        next_before: Option<u64>,
        has_newer: bool,
    ) -> bool {
        match bound {
            HistoryBound::Before(_) => {
                self.older = next_before;
                if let Some(rows) = Rows::new(messages) {
                    if self.pages.len() == HISTORY_PAGES {
                        self.pages.pop_back();
                        self.newer = true;
                    }
                    self.pages.push_front(rows);
                    return true;
                }
            }
            HistoryBound::Latest => {
                let last = self.pages.back().map(|rows| rows.last);
                let overlaps = last.zip(messages.first().zip(messages.last())).filter(
                    |(last, (first, end))| {
                        first.sequence <= last.saturating_add(1) && end.sequence >= *last
                    },
                );
                if let Some((last, _)) = overlaps {
                    self.append(Rows::new(
                        messages
                            .into_iter()
                            .filter(|message| message.sequence > last),
                    ));
                } else {
                    self.pages.clear();
                    self.older = next_before;
                    self.pages.extend(Rows::new(messages));
                }
                self.newer = self.last() < self.live_tail;
            }
            HistoryBound::After(_) => {
                let last = self.last();
                let superseded = messages
                    .last()
                    .is_some_and(|message| message.sequence < last);
                self.append(Rows::new(
                    messages
                        .into_iter()
                        .skip_while(|message| message.sequence <= last),
                ));
                self.newer = (if superseded { self.newer } else { has_newer })
                    || self.last() < self.live_tail;
            }
        }
        false
    }

    fn append(&mut self, rows: Option<Rows>) {
        if let Some(rows) = rows {
            if self.pages.len() == HISTORY_PAGES {
                self.pages.pop_front();
                self.older = self.pages.front().map(|rows| rows.first).filter(|n| *n > 1);
            }
            self.pages.push_back(rows);
        }
    }
}

impl PaneBrowser {
    pub(super) fn bind_chat(owner: &Rc<Self>) {
        let weak = Rc::downgrade(owner);
        owner.view.on_open_workspace_chat(move |id| {
            if let Some(owner) = weak.upgrade()
                && owner.view.get_can_connect()
                && owner.page.get() == Page::Workspaces
                && owner.select_workspace(&id)
            {
                owner.open_workspace_chat();
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_choose_chat_channel(move |id| {
            if let Some(owner) = weak.upgrade()
                && owner.view.get_can_connect()
                && owner.page.get() == Page::History
            {
                owner.open_channel(&id);
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_page_chat_channels(move || {
            if let Some(owner) = weak.upgrade()
                && owner.view.get_can_connect()
                && !owner.view.get_chat_busy()
                && owner.page.get() == Page::History
            {
                owner.load_channels(false);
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
        let weak = Rc::downgrade(owner);
        owner.view.on_retry_chat(move || {
            if let Some(owner) = weak.upgrade()
                && owner.view.get_can_connect()
                && !owner.view.get_chat_busy()
                && owner.page.get() == Page::History
            {
                let retry = owner.catalog.borrow().as_ref().and_then(|c| c.chat.retry);
                match retry {
                    Some(Retry::Channels { initial }) => owner.load_channels(initial),
                    Some(Retry::Watch) => owner.watch_history(),
                    Some(Retry::History(direction)) => owner.load_history(direction),
                    None => (),
                }
            }
        });
    }

    fn reader_anchor(&self) -> Anchor {
        Anchor {
            y: self.view.get_chat_anchor(),
            follows: self.view.get_chat_following_latest(),
        }
    }

    pub(super) fn retain_reader(&self) {
        let anchor = self.reader_anchor();
        if let Some(catalog) = self.catalog.borrow_mut().as_mut() {
            catalog.retain_chat(anchor);
        }
    }

    pub(super) fn pause_reader_watch(&self) -> bool {
        let mut borrowed = self.catalog.borrow_mut();
        let Some(chat) = borrowed.as_mut().map(|c| &mut c.chat) else {
            return false;
        };
        self.view.set_chat_busy(false);
        self.view.set_chat_live(false);
        self.view.set_chat_cached(!chat.history.pages.is_empty());
        std::mem::take(&mut chat.watching)
    }

    pub(super) fn pause_channel_catalog(&self) {
        self.page.set(Page::History);
        self.view.set_chat_busy(false);
        self.set_chat_error(
            Some(Retry::Channels { initial: true }),
            "Channel lookup paused.".into(),
        );
    }

    fn set_chat_error(&self, retry: Option<Retry>, message: slint::SharedString) {
        if let Some(catalog) = self.catalog.borrow_mut().as_mut() {
            catalog.chat.retry = retry;
        }
        self.view.set_chat_error(message);
        self.view.set_chat_can_retry(retry.is_some());
    }

    pub(super) fn clear_reader(&self) {
        self.resume_chat.set(false);
        if let Some(catalog) = self.catalog.borrow_mut().as_mut() {
            catalog.chat = Chat::default();
        }
        self.view.set_reading_chat(false);
        self.view.set_chat_channels(Default::default());
        self.view.set_chat_channels_action_label("".into());
        self.view.set_chat_history(Default::default());
        self.view.set_chat_inserted(Default::default());
        self.view.set_chat_busy(false);
        self.view.set_chat_live(false);
        self.view.set_chat_cached(false);
        self.set_chat_error(None, "".into());
        self.view.set_chat_channel_id("".into());
        self.view.set_chat_channel(-1);
        self.view.set_chat_session("".into());
        self.view.set_chat_workspace("".into());
        self.view.set_chat_older(false);
        self.view.set_chat_newer(false);
    }

    fn open_workspace_chat(self: &Rc<Self>) {
        let names = self.catalog.borrow().as_ref().and_then(|c| {
            let panes = c.panes.as_ref()?;
            let workspace = panes.workspaces.get(c.workspace?)?;
            Some((
                panes.session.name.as_str().into(),
                workspace.workspace_name.as_str().into(),
                workspace.workspace_id.clone(),
            ))
        });
        let Some((session, workspace, workspace_id)) = names else {
            return;
        };
        self.clear_reader();
        self.view.set_chat_session(session);
        self.view.set_chat_workspace(workspace);
        let restored = self.catalog.borrow_mut().as_mut().and_then(|c| {
            let (chat, anchor) = c
                .take_retained_chat(|channel| channel.workspace_id == workspace_id)?
                .into_chat();
            c.chat = chat;
            Some(anchor)
        });
        if let Some(anchor) = restored {
            self.page.set(Page::History);
            self.view.set_reading_chat(true);
            self.show_channel(Some(anchor));
            return;
        }
        self.set_loading(Page::LoadingChannels, "Reading workspace channels…");
        self.view.set_reading_chat(true);
        self.load_channels(true);
    }

    fn load_channels(self: &Rc<Self>, initial: bool) {
        let selected = self.catalog.borrow().as_ref().and_then(|c| {
            let after = if initial {
                None
            } else {
                c.chat.channels.as_ref()?.next_after.clone()
            };
            Some((c.endpoint.clone(), c.panes.clone()?, c.workspace?, after))
        });
        let Some((endpoint, panes, workspace, after)) = selected else {
            return;
        };
        let first = after.is_none();
        self.view.set_chat_busy(true);
        self.set_chat_error(None, "".into());
        let weak = Rc::downgrade(self);
        let operation = move || async move {
            list_workspace_channels(
                &endpoint.config,
                &endpoint.pin,
                &endpoint.identity,
                &panes.session,
                &panes.workspaces[workspace].workspace_id,
                after,
                LOOKUP_DEADLINE,
            )
            .await
        };
        let completed = move |result| {
            if let Some(owner) = weak.upgrade() {
                owner.complete_channels(result, first, initial);
            }
        };
        let result = if initial {
            self.runtime.borrow_mut().lookup(operation, completed)
        } else {
            self.runtime.borrow_mut().lookup_chat(operation, completed)
        };
        if let Err(error) = result {
            self.complete_channels(Err(error), first, initial);
        }
    }

    fn complete_channels(
        self: &Rc<Self>,
        result: anyhow::Result<ChannelPage>,
        first: bool,
        initial: bool,
    ) {
        if !matches!(self.page.get(), Page::LoadingChannels | Page::History) {
            return;
        }
        self.page.set(Page::History);
        self.view.set_chat_busy(false);
        match result {
            Ok(page) => {
                let preferred = if initial {
                    page.channels
                        .iter()
                        .min_by_key(|&channel| channel_order(channel))
                        .map(|channel| channel.id.clone())
                } else {
                    None
                };
                if let Some(c) = self.catalog.borrow_mut().as_mut() {
                    c.chat.channels = Some(Rc::new(page));
                    c.chat.first_channels = first;
                }
                self.publish_channels();
                if let Some(id) = preferred {
                    self.open_channel(id.as_ref());
                }
            }
            Err(error) => {
                self.chat_failed(error, Retry::Channels { initial }, "Channels unavailable")
            }
        }
    }

    fn publish_channels(&self) {
        let borrowed = self.catalog.borrow();
        let Some(chat) = borrowed.as_ref().map(|c| &c.chat) else {
            return;
        };
        let Some(page) = chat.channels.as_ref() else {
            return;
        };
        let mut choices = ordered_channels(page);
        let channel = chat.selected.as_ref().map_or(-1, |selected| {
            if let Some(index) = choices.iter().position(|channel| channel.id == selected.id) {
                index as i32
            } else {
                choices.insert(0, selected);
                0
            }
        });
        self.view.set_chat_channels(ModelRc::new(VecModel::from(
            choices
                .into_iter()
                .map(|channel| ChannelChoice {
                    id: channel.id.as_ref().into(),
                    label: channel.name.as_str().into(),
                })
                .collect::<Vec<_>>(),
        )));
        self.view.set_chat_channel(channel);
        self.view.set_chat_channels_action_label(
            if page.next_after.is_some() {
                "More channels"
            } else if !chat.first_channels {
                "First channels"
            } else {
                ""
            }
            .into(),
        );
    }

    fn open_channel(self: &Rc<Self>, id: &str) {
        let anchor = self.reader_anchor();
        let restored_anchor = {
            let mut borrowed = self.catalog.borrow_mut();
            let Some(catalog) = borrowed.as_mut() else {
                return;
            };
            let chat = &catalog.chat;
            if chat
                .selected
                .as_ref()
                .is_some_and(|channel| channel.id.as_ref() == id)
            {
                return;
            }
            let Some(selected) = chat.channels.as_ref().and_then(|page| {
                page.channels
                    .iter()
                    .find(|channel| channel.id.as_ref() == id)
                    .cloned()
            }) else {
                return;
            };
            let retained = catalog.take_retained_chat(|channel| {
                channel.id == selected.id && channel.workspace_id == selected.workspace_id
            });
            catalog.retain_chat(anchor);
            let chat = &mut catalog.chat;
            chat.selected = Some(selected);
            if let Some(retained) = retained {
                chat.history = retained.history;
                Some(retained.anchor)
            } else {
                chat.history = History::default();
                None
            }
        };
        self.show_channel(restored_anchor);
    }

    fn show_channel(self: &Rc<Self>, anchor: Option<Anchor>) {
        {
            let borrowed = self.catalog.borrow();
            let Some(chat) = borrowed.as_ref().map(|c| &c.chat) else {
                return;
            };
            let Some(channel) = &chat.selected else {
                return;
            };
            self.view.set_chat_channel_id(channel.id.as_ref().into());
            self.publish_history(&chat.history, false);
            self.publish_history_controls(&chat.history);
        }
        if let Some(anchor) = anchor {
            self.view
                .invoke_restore_chat_anchor(anchor.y, anchor.follows);
        }
        self.publish_channels();
        self.watch_history();
    }

    pub(super) fn watch_history(self: &Rc<Self>) {
        let selected = self.catalog.borrow().as_ref().and_then(|c| {
            Some((
                c.endpoint.clone(),
                c.panes.clone()?,
                c.chat.selected.clone()?,
            ))
        });
        let Some((endpoint, panes, channel)) = selected else {
            return;
        };
        let expected = channel.id.clone();
        let finished = expected.clone();
        self.view.set_chat_busy(true);
        self.view.set_chat_live(false);
        self.set_chat_error(None, "".into());
        if let Some(catalog) = self.catalog.borrow_mut().as_mut() {
            catalog.chat.watching = true;
            self.view
                .set_chat_cached(!catalog.chat.history.pages.is_empty());
        }
        let weak = Rc::downgrade(self);
        let completion_owner = weak.clone();
        let started = self.runtime.borrow_mut().watch_chat(
            move |stop, updates| async move {
                watch_channel(
                    &endpoint.config,
                    &endpoint.pin,
                    &endpoint.identity,
                    &panes.session,
                    &channel,
                    stop,
                    updates,
                )
                .await
            },
            move |update| {
                if let Some(owner) = weak.upgrade()
                    && owner.is_channel(expected.as_ref())
                {
                    owner.apply_channel_update(update);
                }
            },
            move |result| {
                if let Some(owner) = completion_owner.upgrade()
                    && owner.is_channel(finished.as_ref())
                    && let Err(error) = result
                {
                    owner.watch_failed(error);
                }
            },
        );
        if let Err(error) = started {
            self.watch_failed(error);
        }
    }

    fn is_channel(&self, id: &str) -> bool {
        self.page.get() == Page::History
            && self.view.get_can_connect()
            && self.view.get_chat_channel_id().as_str() == id
    }

    fn watch_failed(&self, error: anyhow::Error) {
        let cached = {
            let mut borrowed = self.catalog.borrow_mut();
            let Some(chat) = borrowed.as_mut().map(|c| &mut c.chat) else {
                return;
            };
            if !std::mem::take(&mut chat.watching) {
                return;
            }
            !chat.history.pages.is_empty()
        };
        self.runtime.borrow_mut().cancel_chat_lookup();
        self.view.set_chat_busy(false);
        self.view.set_chat_cached(cached);
        self.view.set_chat_live(false);
        self.chat_failed(error, Retry::Watch, "Live updates stopped");
    }

    fn chat_failed(&self, error: anyhow::Error, retry: Retry, context: &str) {
        if error.is::<bkpr_foreground_transport::AuthorityChanged>() {
            self.disconnect();
            self.view
                .set_message(slint::format!("Connection authority changed: {error:#}"));
        } else {
            self.set_chat_error(Some(retry), slint::format!("{context}: {error:#}"));
        }
    }

    fn apply_channel_update(&self, update: ChannelUpdate) {
        let mut borrowed = self.catalog.borrow_mut();
        let Some(chat) = borrowed.as_mut().map(|c| &mut c.chat) else {
            return;
        };
        let history = &mut chat.history;
        let (page, snapshot) = match update {
            ChannelUpdate::Snapshot(page) => (page, true),
            ChannelUpdate::Appended(page) => (page, false),
            ChannelUpdate::Closed => {
                chat.watching = false;
                chat.retry = None;
                self.runtime.borrow_mut().cancel_chat_lookup();
                *history = History::default();
                self.publish_history(history, false);
                self.publish_history_controls(history);
                self.view.set_chat_live(false);
                self.view.set_chat_cached(false);
                self.view.set_chat_can_retry(false);
                self.view.set_chat_busy(false);
                self.view
                    .set_chat_error("Channel is no longer available.".into());
                return;
            }
        };
        let opening = snapshot && !self.view.get_chat_live();
        if opening && history.pages.is_empty() {
            history.observe_live(&page.messages);
            history.update(HistoryBound::Latest, page.messages, page.next_before, false);
            self.publish_history(history, false);
        } else if snapshot && page.messages.is_empty() {
            *history = History::default();
            self.publish_history(history, false);
        } else {
            let follows =
                (opening || !self.view.get_chat_busy()) && self.view.get_chat_following_latest();
            let batch = if snapshot {
                LiveBatch::Snapshot {
                    older: page.next_before,
                }
            } else {
                LiveBatch::Delta {
                    more: page.next_after.is_some(),
                }
            };
            match history.apply_live(page.messages, batch, follows) {
                LiveChange::None => (),
                LiveChange::Page => {
                    let model = self.view.get_chat_history();
                    model
                        .insert_row(model.row_count(), history.pages.back().unwrap().page())
                        .expect("chat history model supports appending");
                }
                LiveChange::Replace => self.publish_history(history, false),
            }
        }
        if opening {
            self.view.set_chat_cached(false);
            self.view.set_chat_live(true);
            self.view.set_chat_busy(false);
        }
        self.publish_history_controls(history);
    }

    fn publish_history_controls(&self, history: &History) {
        self.view.set_chat_older(history.older.is_some());
        self.view.set_chat_newer(history.newer);
    }

    fn load_history(self: &Rc<Self>, direction: i32) {
        if !self.view.get_chat_live() {
            return;
        }
        let selected = self.catalog.borrow().as_ref().and_then(|c| {
            Some((
                c.endpoint.clone(),
                c.panes.clone()?,
                c.chat.selected.clone()?,
                c.chat.history.bound(direction)?,
            ))
        });
        let Some((endpoint, panes, channel, bound)) = selected else {
            return;
        };
        let expected = channel.id.clone();
        self.view.set_chat_busy(true);
        self.set_chat_error(None, "".into());
        let weak = Rc::downgrade(self);
        let result = self.runtime.borrow_mut().lookup_chat(
            move || async move {
                read_channel_history(
                    &endpoint.config,
                    &endpoint.pin,
                    &endpoint.identity,
                    &panes.session,
                    &channel,
                    bound,
                    LOOKUP_DEADLINE,
                )
                .await
            },
            move |result| {
                let Some(owner) = weak.upgrade() else { return };
                if !owner.is_channel(expected.as_ref()) {
                    return;
                }
                owner.view.set_chat_busy(false);
                match result {
                    Ok(page) => {
                        let mut borrowed = owner.catalog.borrow_mut();
                        let Some(chat) = borrowed.as_mut().map(|c| &mut c.chat) else {
                            return;
                        };
                        let inserted = chat.history.update(
                            bound,
                            page.messages,
                            page.next_before,
                            page.next_after.is_some(),
                        );
                        owner.publish_history_controls(&chat.history);
                        if inserted || !matches!(bound, HistoryBound::Before(_)) {
                            owner.publish_history(&chat.history, inserted);
                        }
                    }
                    Err(error) => {
                        owner.chat_failed(error, Retry::History(direction), "History unavailable")
                    }
                }
            },
        );
        if let Err(error) = result {
            self.view.set_chat_busy(false);
            self.chat_failed(error, Retry::History(direction), "History unavailable");
        }
    }

    fn publish_history(&self, history: &History, inserted: bool) {
        self.view.set_chat_inserted(if inserted {
            history.pages[0].model.clone().into()
        } else {
            Default::default()
        });
        self.view.set_chat_history(ModelRc::new(VecModel::from(
            history
                .pages
                .iter()
                .skip(usize::from(inserted))
                .map(Rows::page)
                .collect::<Vec<_>>(),
        )));
        self.view
            .set_chat_history_revision(self.view.get_chat_history_revision().wrapping_add(1));
    }
}

fn channel_order(channel: &ChannelEntry) -> (u8, &str) {
    let order = match (channel.direct, channel.name.as_str()) {
        (false, "#desk") => 0,
        (false, "#team") => 1,
        _ => 2,
    };
    (order, channel.id.as_ref())
}

fn ordered_channels(page: &ChannelPage) -> Vec<&ChannelEntry> {
    let mut channels: Vec<_> = page.channels.iter().collect();
    channels.sort_unstable_by_key(|&channel| channel_order(channel));
    channels
}

#[cfg(test)]
mod tests {
    use super::*;

    fn messages(sequences: std::ops::RangeInclusive<u64>) -> Vec<MessageEntry> {
        sequences
            .map(|sequence| MessageEntry {
                author: "Agent".into(),
                text: sequence.to_string(),
                sequence,
                attachments: Vec::new(),
            })
            .collect()
    }

    fn bodies(history: &History) -> Vec<String> {
        history
            .pages
            .iter()
            .flat_map(|page| page.model.iter().map(|row| row.body.to_string()))
            .collect()
    }

    #[test]
    fn older_prepend_preserves_recent_posts_and_refresh_deduplicates() {
        let mut history = History::default();
        assert!(!history.update(HistoryBound::Latest, messages(5..=7), Some(5), false));
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(5)));
        assert!(history.update(HistoryBound::Before(5), messages(2..=4), Some(2), true));
        assert_eq!(bodies(&history), ["2", "3", "4", "5", "6", "7"]);
        assert_eq!(history.bound(1), None);

        assert!(!history.update(HistoryBound::Latest, messages(6..=8), Some(6), false));
        assert_eq!(bodies(&history), ["2", "3", "4", "5", "6", "7", "8"]);
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(2)));

        assert!(!history.update(HistoryBound::Before(2), Vec::new(), None, false));
        assert_eq!(history.bound(-1), None);
        assert_eq!(bodies(&history), ["2", "3", "4", "5", "6", "7", "8"]);

        assert!(!history.update(HistoryBound::Latest, messages(16..=17), Some(16), false));
        assert_eq!(bodies(&history), ["16", "17"]);
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(16)));
    }

    #[test]
    fn bounded_history_can_move_in_both_directions() {
        let mut history = History::default();
        history.update(HistoryBound::Latest, messages(20..=20), Some(20), false);
        for sequence in (10..20).rev() {
            history.update(
                HistoryBound::Before(sequence + 1),
                messages(sequence..=sequence),
                Some(sequence),
                true,
            );
        }
        assert_eq!(history.pages.len(), HISTORY_PAGES);
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(10)));
        assert_eq!(history.bound(1), Some(HistoryBound::After(17)));

        history.update(HistoryBound::After(17), messages(18..=20), Some(18), false);
        assert_eq!(history.pages.len(), HISTORY_PAGES);
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(11)));
        assert_eq!(history.bound(1), None);
        assert_eq!(
            bodies(&history),
            ["11", "12", "13", "14", "15", "16", "17", "18", "19", "20"],
        );
    }

    #[test]
    fn live_posts_extend_published_rows_without_replacing_the_history_window() {
        let mut history = History::default();
        history.update(HistoryBound::Latest, messages(5..=7), Some(5), false);
        history.update(HistoryBound::Before(5), messages(2..=4), Some(2), true);
        let latest = history.pages.back().unwrap().page().rows;
        assert_eq!(
            history.apply_live(messages(7..=8), LiveBatch::Delta { more: true }, false),
            LiveChange::None,
        );
        assert_eq!(history.bound(1), Some(HistoryBound::After(8)));
        assert_eq!(
            history.apply_live(messages(9..=9), LiveBatch::Delta { more: false }, false),
            LiveChange::None,
        );
        assert_eq!(
            latest
                .iter()
                .map(|row| row.body.to_string())
                .collect::<Vec<_>>(),
            ["5", "6", "7", "8", "9"],
        );
        assert_eq!(bodies(&history), ["2", "3", "4", "5", "6", "7", "8", "9"]);
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(2)));
        assert_eq!(history.bound(1), None);
    }

    #[test]
    fn overflow_preserves_the_reading_window_until_newer_is_requested() {
        let mut history = History::default();
        let tail = LIVE_PAGE_ROWS as u64 + HISTORY_PAGES as u64;
        let latest_first = HISTORY_PAGES as u64 + 1;
        history.update(
            HistoryBound::Latest,
            messages(latest_first..=tail),
            Some(latest_first),
            false,
        );
        for sequence in (2..latest_first).rev() {
            history.update(
                HistoryBound::Before(sequence + 1),
                messages(sequence..=sequence),
                Some(sequence),
                true,
            );
        }
        let before = bodies(&history);
        assert_eq!(
            history.apply_live(
                messages(tail + 1..=tail + 1),
                LiveBatch::Delta { more: false },
                false
            ),
            LiveChange::None,
        );
        assert_eq!(bodies(&history), before);
        assert_eq!(history.bound(1), Some(HistoryBound::After(tail)));

        assert_eq!(
            history.apply_live(
                messages(tail + 2..=tail + 2),
                LiveBatch::Delta { more: false },
                false
            ),
            LiveChange::None,
        );
        history.update(
            HistoryBound::After(tail),
            messages(tail + 1..=tail + 1),
            Some(tail + 1),
            false,
        );
        assert_eq!(history.bound(1), Some(HistoryBound::After(tail + 1)));
        history.update(
            HistoryBound::After(tail + 1),
            messages(tail + 2..=tail + 2),
            Some(tail + 2),
            false,
        );
        assert_eq!(history.last(), tail + 2);
        assert_eq!(history.bound(1), None);
    }

    #[test]
    fn disjoint_live_snapshot_only_replaces_the_window_when_following() {
        let mut history = History::default();
        history.update(HistoryBound::Latest, messages(1..=3), None, false);
        assert_eq!(
            history.apply_live(
                messages(8..=9),
                LiveBatch::Snapshot { older: Some(8) },
                false
            ),
            LiveChange::None,
        );
        assert_eq!(bodies(&history), ["1", "2", "3"]);
        assert_eq!(history.bound(1), Some(HistoryBound::After(3)));
        assert_eq!(
            history.apply_live(
                messages(8..=10),
                LiveBatch::Snapshot { older: Some(8) },
                true
            ),
            LiveChange::Replace,
        );
        assert_eq!(bodies(&history), ["8", "9", "10"]);
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(8)));
        assert_eq!(history.bound(1), None);
    }

    #[test]
    fn reconnect_merges_an_overlapping_snapshot_without_replacing_cached_rows() {
        let mut history = History::default();
        history.update(HistoryBound::Latest, messages(6..=8), Some(6), false);
        history.update(HistoryBound::Before(6), messages(3..=5), Some(3), true);
        let cached_head = history.pages.front().unwrap().model.clone();
        assert_eq!(
            history.apply_live(
                messages(7..=10),
                LiveBatch::Snapshot { older: Some(7) },
                false,
            ),
            LiveChange::None,
        );
        assert!(Rc::ptr_eq(
            &cached_head,
            &history.pages.front().unwrap().model
        ));
        assert_eq!(bodies(&history), ["3", "4", "5", "6", "7", "8", "9", "10"]);
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(3)));
        assert_eq!(history.bound(1), None);
    }

    #[test]
    fn a_page_requested_before_live_delivery_does_not_duplicate_rows() {
        let mut history = History::default();
        history.update(HistoryBound::Latest, messages(1..=3), None, false);
        history.apply_live(messages(4..=5), LiveBatch::Delta { more: false }, true);
        history.update(HistoryBound::After(3), messages(4..=6), Some(4), false);
        assert_eq!(bodies(&history), ["1", "2", "3", "4", "5", "6"]);
    }
}
