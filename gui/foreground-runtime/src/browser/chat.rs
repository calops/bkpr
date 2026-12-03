use super::{Page, PaneBrowser};
use bkpr_foreground_transport::{
    ChannelEntry, ChannelPage, HistoryBound, MessageEntry, list_workspace_channels,
    read_channel_history,
};
use bkpr_mobile_preview::{ChannelChoice, ChatPage, ChatRow};
use slint::{ModelRc, VecModel};
use std::{collections::VecDeque, rc::Rc, time::Duration};

const HISTORY_PAGES: usize = 8;
const LOOKUP_DEADLINE: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct Chat {
    channels: Option<ChannelPage>,
    first_channels: bool,
    selected: Option<ChannelEntry>,
    history: History,
}

#[derive(Default)]
struct History {
    pages: VecDeque<Rows>,
    older: Option<u64>,
    newer: bool,
}

struct Rows {
    first: u64,
    last: u64,
    model: ModelRc<ChatRow>,
}

impl Rows {
    fn new(messages: impl IntoIterator<Item = MessageEntry>) -> Option<Self> {
        let mut messages = messages.into_iter();
        let first = messages.next()?;
        let sequence = first.sequence;
        let mut last = sequence;
        let model = std::iter::once(first)
            .chain(messages)
            .map(|message| {
                last = message.sequence;
                ChatRow {
                    author: message.author.into(),
                    body: message.text.into(),
                    attachments: message.attachments.join(", ").into(),
                }
            })
            .collect::<Vec<_>>();
        Some(Self {
            first: sequence,
            last,
            model: ModelRc::new(VecModel::from(model)),
        })
    }
}

impl History {
    fn bound(&self, direction: i32) -> Option<HistoryBound> {
        match direction {
            -1 => self.older.map(HistoryBound::Before),
            0 => Some(HistoryBound::Latest),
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
                self.newer = false;
            }
            HistoryBound::After(_) => {
                self.append(Rows::new(messages));
                self.newer = has_newer;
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
                if direction == 0 && owner.view.get_chat_channel_id().is_empty() {
                    owner.load_channels(true);
                } else {
                    owner.load_history(direction);
                }
            }
        });
    }

    pub(super) fn clear_reader(&self) {
        if let Some(catalog) = self.catalog.borrow_mut().as_mut() {
            catalog.chat = Chat::default();
        }
        self.view.set_reading_chat(false);
        self.view.set_chat_channels(Default::default());
        self.view.set_chat_channels_action_label("".into());
        self.view.set_chat_history(Default::default());
        self.view.set_chat_inserted(Default::default());
        self.view.set_chat_busy(false);
        self.view.set_chat_error("".into());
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
            ))
        });
        let Some((session, workspace)) = names else {
            return;
        };
        self.clear_reader();
        self.view.set_chat_session(session);
        self.view.set_chat_workspace(workspace);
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
        self.view.set_chat_error("".into());
        let weak = Rc::downgrade(self);
        let result = self.runtime.borrow_mut().lookup(
            move || async move {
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
            },
            move |result| {
                if let Some(owner) = weak.upgrade() {
                    owner.complete_channels(result, first, initial);
                }
            },
        );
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
                    c.chat.channels = Some(page);
                    c.chat.first_channels = first;
                }
                self.publish_channels();
                if let Some(id) = preferred {
                    self.open_channel(id.as_ref());
                }
            }
            Err(error) => self
                .view
                .set_chat_error(slint::format!("Channels unavailable: {error:#}")),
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
        {
            let mut borrowed = self.catalog.borrow_mut();
            let Some(chat) = borrowed.as_mut().map(|c| &mut c.chat) else {
                return;
            };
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
            }) else {
                return;
            };
            chat.selected = Some(selected.clone());
            chat.history = History::default();
        }
        self.view.set_chat_channel_id(id.into());
        self.view.set_chat_history(Default::default());
        self.view.set_chat_inserted(Default::default());
        self.view.set_chat_older(false);
        self.view.set_chat_newer(false);
        self.publish_channels();
        self.load_history(0);
    }

    fn load_history(self: &Rc<Self>, direction: i32) {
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
        self.view.set_chat_error("".into());
        let weak = Rc::downgrade(self);
        let result = self.runtime.borrow_mut().lookup(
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
                let mut borrowed = owner.catalog.borrow_mut();
                let Some(chat) = borrowed.as_mut().map(|c| &mut c.chat) else {
                    return;
                };
                if owner.page.get() != Page::History
                    || chat
                        .selected
                        .as_ref()
                        .is_none_or(|channel| channel.id != expected)
                {
                    return;
                }
                match result {
                    Ok(page) => {
                        let inserted = chat.history.update(
                            bound,
                            page.messages,
                            page.next_before,
                            page.next_after.is_some(),
                        );
                        owner.view.set_chat_older(chat.history.older.is_some());
                        owner.view.set_chat_newer(chat.history.newer);
                        if inserted || !matches!(bound, HistoryBound::Before(_)) {
                            owner.publish_history(&chat.history, inserted);
                        }
                    }
                    Err(error) => owner
                        .view
                        .set_chat_error(slint::format!("History unavailable: {error:#}")),
                }
                owner.view.set_chat_busy(false);
            },
        );
        if let Err(error) = result {
            self.view.set_chat_busy(false);
            self.view
                .set_chat_error(slint::format!("History unavailable: {error:#}"));
        }
    }

    fn publish_history(&self, history: &History, inserted: bool) {
        self.view.set_chat_inserted(if inserted {
            history.pages[0].model.clone()
        } else {
            Default::default()
        });
        self.view.set_chat_history(ModelRc::new(VecModel::from(
            history
                .pages
                .iter()
                .skip(usize::from(inserted))
                .map(|rows| ChatPage {
                    rows: rows.model.clone(),
                })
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
    use slint::Model;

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
}
