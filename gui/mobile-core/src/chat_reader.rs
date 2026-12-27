//! The state of one workspace's chat: channel choices, live delivery, history reads and the
//! message a notification points at.
//!
//! The front end runs the reads this state asks for and reports their results back.

use crate::chat_history::{History, LiveBatch, LiveChange, PostRows, channel_order};
use bkpr_foreground_transport::{ChannelEntry, ChannelId, ChannelPage, HistoryBound, HistoryPage};
use std::collections::VecDeque;

const RETAINED_HISTORIES: usize = 3;

/// Why the channel catalog is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogLookup {
    /// Entering the workspace's chat.
    Initial,
    /// The next or first catalog page, on request.
    Page,
    /// Finding the channel of a [`ChatTarget`].
    Target,
}

/// What the retry action repeats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retry {
    /// Watching the selected channel.
    Watch,
    /// Reading the catalog.
    Catalog(CatalogLookup),
    /// Reading history.
    History(HistoryBound),
}

/// One bounded read.
#[derive(Default)]
pub enum LookupState<T> {
    /// Nothing in flight.
    #[default]
    Idle,
    /// In flight.
    Pending,
    /// What failed, and the message to show.
    Failed(T, String),
}

impl<T> LookupState<T> {
    /// Whether the read is in flight.
    pub fn pending(&self) -> bool {
        matches!(self, Self::Pending)
    }

    /// Forget a read in flight, keeping a failure.
    pub fn cancel_pending(&mut self) {
        if self.pending() {
            *self = Self::Idle;
        }
    }
}

/// Live delivery of the selected channel.
#[derive(Default)]
pub enum WatchState {
    /// Not watching.
    #[default]
    Stopped,
    /// Connecting, before the watch caught up.
    Opening,
    /// Caught up with the channel.
    Current,
    /// Reconnecting after having been current.
    Recovering,
    /// Stopped with this message.
    Failed(String),
    /// The channel was closed.
    Closed(ChannelId),
}

impl WatchState {
    /// Whether a watch is running.
    pub fn active(&self) -> bool {
        matches!(self, Self::Opening | Self::Current | Self::Recovering)
    }
}

/// A message to show, as a notification names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatTarget {
    /// Its channel.
    pub channel_id: String,
    /// Its message ID.
    pub message_id: String,
    /// Its channel sequence.
    pub sequence: u64,
}

/// The workspace's channel catalog and the quick choices ahead of it.
pub struct Channels {
    /// First catalog page.
    pub first: ChannelPage,
    /// The later page shown instead, if any.
    pub page: Option<ChannelPage>,
    /// Up to three quick choices, most recent first.
    pub recent: VecDeque<ChannelEntry>,
}

impl Channels {
    /// The catalog page shown.
    pub fn current(&self) -> &ChannelPage {
        self.page.as_ref().unwrap_or(&self.first)
    }

    /// Quick choices, then the rest of the shown page.
    pub fn choices(&self) -> impl Iterator<Item = &ChannelEntry> {
        self.recent.iter().chain(
            self.current()
                .channels
                .iter()
                .filter(|channel| !self.recent.iter().any(|entry| entry.id == channel.id)),
        )
    }

    /// A choice by ID.
    pub fn find(&self, id: &str) -> Option<&ChannelEntry> {
        self.choices().find(|channel| channel.id.as_ref() == id)
    }

    /// Add a channel found outside the read pages.
    pub fn insert(&mut self, channel: ChannelEntry) {
        for channels in std::iter::once(&mut self.first.channels)
            .chain(self.page.as_mut().map(|page| &mut page.channels))
        {
            if !channels.iter().any(|entry| entry.id == channel.id) {
                channels.push(channel.clone());
                channels.sort_unstable_by(|a, b| channel_order(a).cmp(&channel_order(b)));
            }
        }
    }

    /// Make room for an opened channel among the first three choices.
    pub fn visit(&mut self, channel: ChannelEntry) {
        if self.choices().take(3).any(|entry| entry.id == channel.id) {
            let count = self.choices().take(3).count();
            if self.recent.len() != count {
                self.recent = self.choices().take(3).cloned().collect();
            }
            return;
        }
        let mut recent = self.choices().take(2).cloned().collect::<VecDeque<_>>();
        recent.push_front(channel);
        self.recent = recent;
    }

    fn reconcile_recent(&mut self) {
        let current = self.page.as_ref().unwrap_or(&self.first);
        for entry in &mut self.recent {
            if let Some(new) = current
                .channels
                .iter()
                .find(|channel| channel.id == entry.id)
            {
                entry.clone_from(new);
            }
        }
    }

    /// Label of the action that reads another catalog page, if there is one.
    pub fn page_action(&self) -> Option<&'static str> {
        if self.current().next_after.is_some() {
            Some("More channels")
        } else if self.page.is_some() {
            Some("First channels")
        } else {
            None
        }
    }
}

struct ChannelHistory<R, A> {
    channel: ChannelEntry,
    history: History<R>,
    anchor: A,
}

/// One workspace's chat: its channels, the selected channel's history and every read in flight.
///
/// `R` holds a page of rows, `A` a reading position and `I` the front end's image cache; the last
/// two are only kept with the history they belong to.
pub struct Reader<R, A, I> {
    /// Catalog, once read.
    pub channels: Option<Channels>,
    /// Selected channel.
    pub selected: Option<ChannelEntry>,
    /// Its shown posts.
    pub history: History<R>,
    /// Live delivery.
    pub watch: WatchState,
    /// Catalog read.
    pub catalog_lookup: LookupState<CatalogLookup>,
    /// History read.
    pub history_lookup: LookupState<HistoryBound>,
    /// Image cache.
    pub images: I,
    /// Message to show once its channel is open.
    pub target: Option<ChatTarget>,
    /// Message to find in the open channel.
    pub message_target: Option<ChatTarget>,
    /// A failure without a retry.
    pub notice: Option<String>,
    inactive: VecDeque<ChannelHistory<R, A>>,
}

impl<R: PostRows, A, I: Default> Default for Reader<R, A, I> {
    fn default() -> Self {
        Self {
            channels: None,
            selected: None,
            history: History::default(),
            watch: WatchState::default(),
            catalog_lookup: LookupState::default(),
            history_lookup: LookupState::default(),
            images: I::default(),
            target: None,
            message_target: None,
            notice: None,
            inactive: VecDeque::new(),
        }
    }
}

/// What follows a catalog read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CatalogNext {
    /// Open this channel.
    Open(ChannelId),
    /// Look for the target's channel beyond the read pages.
    FindTarget,
    /// Nothing.
    Stay,
}

/// The next step towards a [`ChatTarget`] in the open channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetStep {
    /// Nothing to do yet.
    Wait,
    /// The message is shown.
    Found(ChatTarget),
    /// Read this history first.
    Read(HistoryBound),
    /// The message does not exist any more; a notice says so.
    Gone,
}

const MESSAGE_GONE: &str = "Notification message is no longer available.";

impl<R: PostRows, A, I> Reader<R, A, I> {
    /// Forget reads in flight.
    pub fn cancel_pending_lookups(&mut self) {
        self.catalog_lookup.cancel_pending();
        self.history_lookup.cancel_pending();
    }

    /// The failure to show first, and what repeats it.
    pub fn retry(&self) -> Option<(Retry, &str)> {
        if let WatchState::Failed(error) = &self.watch {
            Some((Retry::Watch, error))
        } else if let LookupState::Failed(bound, error) = &self.history_lookup {
            Some((Retry::History(*bound), error))
        } else if let LookupState::Failed(lookup, error) = &self.catalog_lookup {
            Some((Retry::Catalog(*lookup), error))
        } else {
            None
        }
    }

    fn targets_after(&self, sequence: u64) -> bool {
        self.message_target
            .as_ref()
            .is_some_and(|target| target.sequence == sequence.saturating_add(1))
    }

    /// Whether a read for `bound` looks for the message target.
    pub fn targets_bound(&self, bound: HistoryBound) -> bool {
        matches!(bound, HistoryBound::After(sequence) if self.targets_after(sequence))
    }

    /// Drop a history failure that no longer matters. Returns whether it did.
    pub fn clear_obsolete_history_failure(&mut self) -> bool {
        if let LookupState::Failed(bound, _) = self.history_lookup {
            let obsolete = match bound {
                HistoryBound::After(sequence) => !self.targets_after(sequence),
                _ => !self.history.has_bound(bound),
            };
            if obsolete {
                self.history_lookup = LookupState::Idle;
                return true;
            }
        }
        false
    }

    /// Look for the target message once its channel is selected.
    pub fn apply_target(&mut self) {
        let Some(target) = self.target.clone() else {
            return;
        };
        if self
            .selected
            .as_ref()
            .is_some_and(|channel| channel.id.as_ref() == target.channel_id)
        {
            self.message_target = Some(target);
            self.target = None;
        }
    }

    /// Select a channel, keeping three inactive histories with their reading position.
    ///
    /// Returns the position to restore.
    pub fn switch_to(&mut self, selected: ChannelEntry, anchor: A) -> Option<A> {
        let retained = self
            .inactive
            .iter()
            .position(|saved| {
                saved.channel.id == selected.id
                    && saved.channel.workspace_id == selected.workspace_id
            })
            .and_then(|index| self.inactive.remove(index));
        if let Some(channel) = self.selected.replace(selected)
            && self.history.loaded
        {
            if self.inactive.len() == RETAINED_HISTORIES {
                self.inactive.pop_front();
            }
            self.inactive.push_back(ChannelHistory {
                channel,
                history: std::mem::take(&mut self.history),
                anchor,
            });
        }
        let (history, restored) = retained
            .map(|saved| (saved.history, Some(saved.anchor)))
            .unwrap_or_default();
        self.history = history;
        restored
    }

    /// Stop and forget everything tied to the visit, keeping channels and histories.
    pub fn retain(&mut self) {
        self.watch = WatchState::Stopped;
        self.cancel_pending_lookups();
        self.target = None;
        self.message_target = None;
        self.notice = None;
        if matches!(
            self.catalog_lookup,
            LookupState::Failed(CatalogLookup::Target, _)
        ) {
            self.catalog_lookup = LookupState::Idle;
        }
        if matches!(
            self.history_lookup,
            LookupState::Failed(HistoryBound::After(_), _)
        ) {
            self.history_lookup = LookupState::Idle;
        }
    }

    /// Whether history or live delivery is still loading.
    pub fn history_busy(&self) -> bool {
        matches!(self.watch, WatchState::Opening) || self.history_lookup.pending()
    }

    /// The failure to show, and whether the retry action applies.
    pub fn failure(&self) -> Option<(&str, bool)> {
        if let Some((_, error)) = self.retry() {
            Some((error, true))
        } else if let Some(notice) = &self.notice {
            Some((notice, false))
        } else if matches!(self.watch, WatchState::Closed(_)) {
            Some(("Channel is no longer available.", false))
        } else {
            None
        }
    }

    /// Take a catalog page. `first` is whether it is the first one.
    pub fn catalog_read(
        &mut self,
        mut page: ChannelPage,
        first: bool,
        lookup: CatalogLookup,
    ) -> CatalogNext {
        page.channels
            .sort_unstable_by(|a, b| channel_order(a).cmp(&channel_order(b)));
        if let WatchState::Closed(id) = &self.watch {
            page.channels.retain(|channel| channel.id != *id);
        }
        let default = if lookup == CatalogLookup::Initial && self.target.is_none() {
            page.channels.first().map(|channel| channel.id.clone())
        } else {
            None
        };
        if first {
            let recent = self
                .channels
                .take()
                .map(|channels| channels.recent)
                .unwrap_or_default();
            self.channels = Some(Channels {
                first: page,
                page: None,
                recent,
            });
        } else if let Some(channels) = &mut self.channels {
            channels.page = Some(page);
        }
        if let Some(channels) = &mut self.channels {
            channels.reconcile_recent();
        }
        self.catalog_lookup = LookupState::Idle;
        if let Some(target) = &self.target {
            self.channels
                .as_ref()
                .and_then(|channels| channels.find(&target.channel_id))
                .map_or(CatalogNext::FindTarget, |found| {
                    CatalogNext::Open(found.id.clone())
                })
        } else if let Some(id) = default {
            CatalogNext::Open(id)
        } else {
            CatalogNext::Stay
        }
    }

    /// Record that the target's channel does not exist any more.
    pub fn target_channel_gone(&mut self) {
        self.target = None;
        self.catalog_lookup = LookupState::Idle;
        self.notice = Some("Notification channel is no longer available.".into());
    }

    /// Open a listed channel, unless it is already selected.
    ///
    /// Returns the position to restore, or `None` when nothing changed.
    pub fn open(&mut self, id: &str, anchor: A) -> Option<Option<A>> {
        if self
            .selected
            .as_ref()
            .is_some_and(|channel| channel.id.as_ref() == id)
        {
            if self.target.is_some() {
                self.notice = None;
            }
            self.apply_target();
            return None;
        }
        let channels = self.channels.as_mut()?;
        let selected = channels.find(id).cloned()?;
        channels.visit(selected.clone());
        self.catalog_lookup = LookupState::Idle;
        self.history_lookup = LookupState::Idle;
        self.watch = WatchState::Stopped;
        self.message_target = None;
        self.notice = None;
        let restored = self.switch_to(selected, anchor);
        self.apply_target();
        Some(restored)
    }

    /// Drop the selected channel after it was closed.
    pub fn close(&mut self) -> Option<ChannelEntry> {
        let closed = self.selected.take()?;
        if let Some(channels) = &mut self.channels {
            channels.recent.retain(|entry| entry.id != closed.id);
            for page in std::iter::once(&mut channels.first).chain(&mut channels.page) {
                page.channels.retain(|channel| channel.id != closed.id);
            }
        }
        self.watch = WatchState::Closed(closed.id.clone());
        self.history_lookup = LookupState::Idle;
        self.history = History::default();
        self.message_target = None;
        self.notice = None;
        Some(closed)
    }

    /// Take a page from the watch. `following` is whether the reader is at the latest post.
    pub fn live_page(&mut self, page: HistoryPage, snapshot: bool, following: bool) -> LiveChange {
        let history = &mut self.history;
        if snapshot && (history.pages.is_empty() || page.messages.is_empty()) {
            let changed = !history.loaded || !history.pages.is_empty() || !page.messages.is_empty();
            history.latest(page.messages, page.next_before);
            return if changed {
                LiveChange::Replace
            } else {
                LiveChange::None
            };
        }
        let follows = !self.history_lookup.pending() && following;
        let batch = if snapshot {
            LiveBatch::Snapshot {
                older: page.next_before,
            }
        } else {
            LiveBatch::Delta {
                more: page.next_after.is_some(),
            }
        };
        history.apply_live(page.messages, batch, follows)
    }

    /// Whether a read for `bound` may start.
    pub fn may_read(&self, bound: HistoryBound) -> bool {
        !self.history_lookup.pending()
            && if matches!(bound, HistoryBound::After(_)) {
                self.targets_bound(bound)
            } else {
                self.history.has_bound(bound)
            }
    }

    /// Take a history read that started when `requested_tail` was the last shown post.
    ///
    /// Returns whether posts were inserted above the reader, or `None` when nothing changed.
    pub fn history_read(
        &mut self,
        result: Result<HistoryPage, String>,
        bound: HistoryBound,
        requested_tail: u64,
    ) -> Option<bool> {
        self.history_lookup = LookupState::Idle;
        let page = match result {
            Ok(page) => page,
            Err(error) => {
                if self.history.has_bound(bound) || self.targets_bound(bound) {
                    self.history_lookup =
                        LookupState::Failed(bound, format!("History unavailable: {error}"));
                }
                return None;
            }
        };
        match bound {
            HistoryBound::Before(_) => (self.history.has_bound(bound)
                && self.history.prepend(page.messages, page.next_before))
            .then_some(true),
            HistoryBound::Latest => {
                self.history
                    .complete_latest(page.messages, page.next_before, requested_tail);
                Some(false)
            }
            HistoryBound::After(sequence) => {
                let target = self
                    .message_target
                    .as_ref()
                    .filter(|target| target.sequence == sequence.saturating_add(1))?;
                let found = page.messages.first().is_some_and(|message| {
                    message.sequence == target.sequence
                        && message
                            .presentation
                            .id
                            .as_ref()
                            .is_some_and(|id| id.as_ref() == target.message_id)
                });
                if !found {
                    self.message_gone();
                    return None;
                }
                self.history
                    .jump(page.messages, page.next_before, page.next_after.is_some());
                Some(false)
            }
        }
    }

    /// Work towards the message target. `shown` tells whether a page holds a message ID.
    pub fn advance_target(&mut self, shown: impl Fn(&R, &str) -> bool) -> TargetStep {
        let Some(target) = &self.message_target else {
            return TargetStep::Wait;
        };
        let pages = &self.history.pages;
        if pages
            .iter()
            .any(|page| shown(&page.rows, &target.message_id))
        {
            self.notice = None;
            return self
                .message_target
                .take()
                .map_or(TargetStep::Wait, TargetStep::Found);
        }
        let (Some(first), Some(last)) = (pages.front(), pages.back()) else {
            return TargetStep::Wait;
        };
        if target.sequence < first.first {
            if self.history.older.is_none() {
                self.message_gone();
                return TargetStep::Gone;
            }
            if !matches!(self.history_lookup, LookupState::Idle) {
                return TargetStep::Wait;
            }
            return TargetStep::Read(HistoryBound::After(target.sequence.saturating_sub(1)));
        }
        if target.sequence > last.last {
            return TargetStep::Wait;
        }
        self.message_gone();
        TargetStep::Gone
    }

    fn message_gone(&mut self) {
        self.message_target = None;
        self.notice = Some(MESSAGE_GONE.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_access_stays_put_until_an_overflow_channel_is_opened() {
        let entry = |name: &str| ChannelEntry {
            workspace_id: "workspace".into(),
            id: ChannelId(name.into()),
            name: name.into(),
            direct: false,
            can_post: true,
        };
        let mut channels = Channels {
            first: ChannelPage {
                channels: ["desk", "team", "coordinator", "extra", "another"]
                    .map(entry)
                    .into(),
                next_after: None,
            },
            page: None,
            recent: VecDeque::new(),
        };
        let names = |channels: &Channels| {
            channels
                .choices()
                .map(|channel| channel.name.clone())
                .collect::<Vec<_>>()
        };

        for name in ["desk", "team", "coordinator", "desk"] {
            channels.visit(entry(name));
            assert_eq!(
                names(&channels),
                ["desk", "team", "coordinator", "extra", "another"]
            );
        }

        channels.page = Some(ChannelPage {
            channels: vec![entry("later")],
            next_after: None,
        });
        assert_eq!(names(&channels), ["desk", "team", "coordinator", "later"]);
        channels.page = None;

        channels.visit(entry("extra"));
        assert_eq!(
            names(&channels),
            ["extra", "desk", "team", "coordinator", "another"]
        );
        for name in ["team", "desk", "extra"] {
            channels.visit(entry(name));
            assert_eq!(
                names(&channels),
                ["extra", "desk", "team", "coordinator", "another"]
            );
        }

        channels.visit(entry("coordinator"));
        assert_eq!(
            names(&channels),
            ["coordinator", "extra", "desk", "team", "another"]
        );
    }
}
