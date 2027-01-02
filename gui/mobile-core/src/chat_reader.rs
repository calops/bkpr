//! The state of one workspace's chat: channel choices, live delivery, history reads and the
//! message a notification points at.
//!
//! The front end runs the reads this state asks for and reports their results back.

use crate::chat_history::{History, LiveBatch, LiveChange, PostRows, channel_order};
use bkpr_foreground_transport::{
    ChannelEntry, ChannelId, ChannelPage, HistoryBound, HistoryPage, OpenForms, OpenQuestions,
};
use std::collections::VecDeque;

const RETAINED_HISTORIES: usize = 3;
const VISITED_CHANNELS: usize = 64;
const VISITED_WORKSPACES: usize = 32;

/// The channels visited in each workspace of a remote while the app runs. They outlive the
/// [`Reader`] that shows one of those workspaces.
#[derive(Default)]
pub struct Visits(VecDeque<(String, String, VecDeque<ChannelEntry>)>);

impl Visits {
    /// Keep what was visited in `workspace` of `session`, the last one first.
    pub fn keep(&mut self, session: &str, workspace: &str, recent: VecDeque<ChannelEntry>) {
        self.take(session, workspace);
        if !recent.is_empty() {
            self.0
                .push_front((session.to_owned(), workspace.to_owned(), recent));
            self.0.truncate(VISITED_WORKSPACES);
        }
    }

    /// Hand back what was kept for `workspace` of `session`.
    pub fn take(&mut self, session: &str, workspace: &str) -> VecDeque<ChannelEntry> {
        let kept = (self.0.iter())
            .position(|(of, place, _)| of == session && place == workspace)
            .and_then(|index| self.0.remove(index));
        kept.map(|(_, _, recent)| recent).unwrap_or_default()
    }
}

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

/// The workspace's channel catalog and the visited channels ahead of it.
pub struct Channels {
    /// First catalog page.
    pub first: ChannelPage,
    /// The later page shown instead, if any.
    pub page: Option<ChannelPage>,
    /// Visited channels, the last one first.
    pub recent: VecDeque<ChannelEntry>,
}

impl Channels {
    /// The catalog page shown.
    pub fn current(&self) -> &ChannelPage {
        self.page.as_ref().unwrap_or(&self.first)
    }

    /// Visited channels by their last visit, then the rest of the shown page.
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

    /// Put an opened channel first.
    pub fn visit(&mut self, channel: ChannelEntry) {
        self.recent.retain(|entry| entry.id != channel.id);
        self.recent.push_front(channel);
        self.recent.truncate(VISITED_CHANNELS);
    }

    fn reconcile_recent(&mut self) {
        if self.first.next_after.is_none() {
            let listed = &self.first.channels;
            self.recent
                .retain(|entry| listed.iter().any(|channel| channel.id == entry.id));
        }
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
    /// Channels visited before the catalog was read, the last one first.
    visited: VecDeque<ChannelEntry>,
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
    /// Forms waiting in the workspace, once the watch reported them.
    pub open_forms: Option<OpenForms>,
    inactive: VecDeque<ChannelHistory<R, A>>,
}

impl<R: PostRows, A, I: Default> Default for Reader<R, A, I> {
    fn default() -> Self {
        Self {
            channels: None,
            visited: VecDeque::new(),
            selected: None,
            history: History::default(),
            watch: WatchState::default(),
            catalog_lookup: LookupState::default(),
            history_lookup: LookupState::default(),
            images: I::default(),
            target: None,
            message_target: None,
            notice: None,
            open_forms: None,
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

const MESSAGE_GONE: &str = "That message is no longer available.";

impl<R: PostRows, A, I> Reader<R, A, I> {
    /// A reader that has read nothing yet, of a workspace whose channels in `visited` were visited
    /// before, the last one first.
    pub fn returning(visited: VecDeque<ChannelEntry>) -> Self
    where
        Self: Default,
    {
        Self {
            visited,
            ..Self::default()
        }
    }

    /// Take the visited channels, the last one first.
    pub fn take_visited(&mut self) -> VecDeque<ChannelEntry> {
        match &mut self.channels {
            Some(channels) => std::mem::take(&mut channels.recent),
            None => std::mem::take(&mut self.visited),
        }
    }

    /// Every copy of a channel, listed, visited or open.
    pub fn entries_mut(&mut self) -> impl Iterator<Item = &mut ChannelEntry> {
        let listed = self.channels.iter_mut().flat_map(|channels| {
            (channels.recent.iter_mut())
                .chain(&mut channels.first.channels)
                .chain(channels.page.iter_mut().flat_map(|page| &mut page.channels))
        });
        listed.chain(&mut self.visited).chain(&mut self.selected)
    }

    /// The forms waiting in `channel`, if it still takes answers: as the watch last reported them,
    /// or as it was listed.
    pub fn open_questions<'a>(&'a self, channel: &'a ChannelEntry) -> Option<&'a OpenQuestions> {
        if !channel.can_post {
            return None;
        }
        match &self.open_forms {
            Some(forms) => forms.get(&channel.id),
            None => channel.open_questions.as_ref(),
        }
    }

    /// Look for a post of the open channel, in place of any other and of repeating a failed read.
    /// Ask [`Reader::advance_target`] next.
    pub fn seek(&mut self, target: ChatTarget) {
        self.target = None;
        self.message_target = Some(target);
        self.notice = None;
        if matches!(self.history_lookup, LookupState::Failed(..)) {
            self.history_lookup = LookupState::Idle;
        }
    }

    /// Whether the post looked for turned out to be gone, or couldn't be read.
    pub fn target_failed(&self) -> bool {
        (self.message_target.is_none() && self.notice.is_some())
            || matches!(
                self.history_lookup,
                LookupState::Failed(HistoryBound::After(_), _)
            )
    }

    /// Give up the post looked for, and what was reported about it.
    pub fn abandon_target(&mut self) {
        self.message_target = None;
        self.notice = None;
        if matches!(
            self.history_lookup,
            LookupState::Failed(HistoryBound::After(_), _)
        ) {
            self.history_lookup = LookupState::Idle;
        }
    }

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
            let recent = self.channels.take().map_or_else(
                || std::mem::take(&mut self.visited),
                |channels| channels.recent,
            );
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
        if !self.history.loaded {
            return TargetStep::Wait;
        }
        if let (Some(first), Some(last)) = (pages.front(), pages.back())
            && (target.sequence >= first.first && target.sequence <= last.last
                || target.sequence < first.first && self.history.older.is_none())
        {
            self.message_gone();
            return TargetStep::Gone;
        }
        if !matches!(self.history_lookup, LookupState::Idle) {
            return TargetStep::Wait;
        }
        TargetStep::Read(HistoryBound::After(target.sequence.saturating_sub(1)))
    }

    fn message_gone(&mut self) {
        self.message_target = None;
        self.notice = Some(MESSAGE_GONE.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> ChannelEntry {
        ChannelEntry {
            workspace_id: "workspace".into(),
            id: ChannelId(name.into()),
            name: name.into(),
            direct: false,
            can_post: true,
            open_questions: None,
        }
    }

    fn page(names: &[&str], next_after: Option<&str>) -> ChannelPage {
        ChannelPage {
            channels: names.iter().map(|name| entry(name)).collect(),
            next_after: next_after.map(|name| ChannelId(name.into())),
        }
    }

    fn names(channels: &Channels) -> Vec<&str> {
        channels
            .choices()
            .map(|channel| channel.name.as_str())
            .collect()
    }

    #[test]
    fn choices_follow_the_last_visit_and_then_the_catalog() {
        let mut channels = Channels {
            first: page(&["desk", "team", "extra", "another"], Some("another")),
            page: None,
            recent: VecDeque::new(),
        };
        assert_eq!(names(&channels), ["desk", "team", "extra", "another"]);
        for (visited, expected) in [
            ("extra", ["extra", "desk", "team", "another"]),
            ("team", ["team", "extra", "desk", "another"]),
            ("extra", ["extra", "team", "desk", "another"]),
        ] {
            channels.visit(entry(visited));
            assert_eq!(names(&channels), expected);
        }
        channels.page = Some(page(&["later"], None));
        assert_eq!(names(&channels), ["extra", "team", "later"]);
    }

    #[test]
    fn visits_come_back_with_the_workspace_but_not_with_a_closed_channel() {
        let mut visits = Visits::default();
        visits.keep(
            "session",
            "workspace",
            [entry("gone"), entry("team")].into(),
        );
        assert!(visits.take("session", "elsewhere").is_empty());
        assert!(visits.take("another", "workspace").is_empty());

        let mut reader = Reader::<Vec<crate::chat_history::Post<Plain>>, (), ()>::returning(
            visits.take("session", "workspace"),
        );
        assert!(visits.take("session", "workspace").is_empty());
        reader.catalog_read(page(&["desk", "team"], None), true, CatalogLookup::Initial);
        assert_eq!(names(reader.channels.as_ref().unwrap()), ["team", "desk"]);
    }

    #[derive(Clone, Default)]
    struct Plain;

    impl crate::chat_markdown::InlineText for Plain {
        fn plain(_: &str) -> Self {
            Self
        }
        fn from_markdown(_: &str) -> Option<Self> {
            Some(Self)
        }
    }
}
