mod composer;
mod images;

use super::{Catalog, Page, PaneBrowser};
use crate::EndpointRequest;
use bkpr_foreground_transport::{
    AttachmentDescriptor, AttachmentId, ChannelEntry, ChannelId, ChannelPage, ChannelUpdate,
    DownloadedAttachment, HistoryBound, HistoryPage, MAX_ATTACHMENT_BYTES, MessageEntry,
    PostIntent, download_attachment_with_progress, find_workspace_channel, list_workspace_channels,
    new_post_key, read_channel_history, upload_channel_file, watch_channel,
};
use bkpr_mobile_preview::{
    AttachmentCaption, ChannelChoice, ChatAttachment, ChatIntent, ChatPage, ChatPreview, ChatRow,
    chat_markdown_with_attachments,
};
pub(super) use composer::Composer;
use slint::{Model, ModelRc, SharedString, VecModel};
use std::{
    collections::{HashSet, VecDeque},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

const HISTORY_PAGES: usize = 8;
const RETAINED_HISTORIES: usize = 3;
const LIVE_PAGE_ROWS: usize = 64;
const LIVE_PAGE_BYTES: usize = 256 * 1024;
const LOOKUP_DEADLINE: Duration = Duration::from_secs(30);
const UPLOAD_DEADLINE: Duration = Duration::from_secs(600);
static NEXT_TRANSFER: AtomicU64 = AtomicU64::new(1);

type Export = dyn Fn(u64, &DownloadedAttachment) -> anyhow::Result<()>;

/// Lifecycle of one explicit attachment download before platform handoff.
///
/// `started` runs on the foreground event thread. `progress` and `ended` may
/// run on a download or foreground thread, so implementations must be cheap,
/// thread-safe and must not call back into the browser.
pub trait AttachmentExportObserver: Send + Sync {
    /// One verified download started with its display name.
    fn started(&self, transfer: u64, name: &str);
    /// Cumulative bytes written to the private download file and its exact total.
    fn progress(&self, transfer: u64, copied: u64, total: u64);
    /// The transfer ended without platform handoff because it failed or was cancelled.
    fn ended(&self, transfer: u64);
}

struct NoopObserver;

impl AttachmentExportObserver for NoopObserver {
    fn started(&self, _: u64, _: &str) {}
    fn progress(&self, _: u64, _: u64, _: u64) {}
    fn ended(&self, _: u64) {}
}

struct ExportTransfer {
    transfer: u64,
    observer: Arc<dyn AttachmentExportObserver>,
    handed_off: bool,
}

impl ExportTransfer {
    fn new(transfer: u64, observer: Arc<dyn AttachmentExportObserver>) -> Self {
        Self {
            transfer,
            observer,
            handed_off: false,
        }
    }

    fn hand_off(mut self) {
        self.handed_off = true;
    }
}

impl Drop for ExportTransfer {
    fn drop(&mut self) {
        if !self.handed_off {
            self.observer.ended(self.transfer);
        }
    }
}

struct DownloadedExport {
    attachment: DownloadedAttachment,
    transfer: ExportTransfer,
}

fn file_glyph(name: &str, mime: &str) -> SharedString {
    let glyph = bkpr_file_icons::resolve(name, mime).glyph;
    let mut buffer = [0; 4];
    SharedString::from(&*glyph.encode_utf8(&mut buffer))
}

pub(super) struct AttachmentExport {
    directory: PathBuf,
    publish: Box<Export>,
    observer: Arc<dyn AttachmentExportObserver>,
}

#[derive(Clone)]
struct AttachmentTarget {
    host: String,
    endpoint: Arc<EndpointRequest>,
    panes: Arc<crate::PaneCatalog>,
    channel: ChannelEntry,
}

struct PendingUpload {
    target: AttachmentTarget,
    upload_id: u64,
    temp: RemoveFile,
    name: String,
    mime: String,
}

struct PendingPick {
    pick_id: i32,
    target: AttachmentTarget,
    caret: i32,
    draft_revision: u64,
}

#[derive(Default)]
pub(super) struct AttachmentFlow {
    picker: Option<Rc<dyn Fn(i32) -> anyhow::Result<()>>>,
    next_pick: i32,
    pending_pick: Option<PendingPick>,
    pending_upload: Option<PendingUpload>,
    active_upload: Option<(AttachmentTarget, u64)>,
}

struct RemoveFile(PathBuf);
impl Drop for RemoveFile {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

fn discard_temp(path: &Path) {
    let _ = std::fs::remove_file(path);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CatalogLookup {
    Initial,
    Page,
    Target,
}

enum Retry {
    Watch,
    Catalog(CatalogLookup),
    History(HistoryBound),
}

#[derive(Default)]
enum LookupState<T> {
    #[default]
    Idle,
    Pending,
    Failed(T, slint::SharedString),
}

impl<T> LookupState<T> {
    fn pending(&self) -> bool {
        matches!(self, Self::Pending)
    }

    fn cancel_pending(&mut self) {
        if self.pending() {
            *self = Self::Idle;
        }
    }
}

#[derive(Default)]
enum WatchState {
    #[default]
    Stopped,
    Opening,
    Current,
    Recovering,
    Failed(slint::SharedString),
    Closed(ChannelId),
}

impl WatchState {
    fn active(&self) -> bool {
        matches!(self, Self::Opening | Self::Current | Self::Recovering)
    }
}

/// Foreground work to restart after a lifecycle pause, independent of manual retries.
#[derive(Clone, Copy)]
pub(super) enum ResumeChat {
    Channels,
    Watch,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ChatTarget {
    pub channel_id: String,
    pub message_id: String,
    pub sequence: u64,
}

#[derive(Default)]
pub(super) struct Chat {
    channels: Option<Channels>,
    selected: Option<ChannelEntry>,
    history: History,
    inactive: VecDeque<ChannelHistory>,
    watch: WatchState,
    catalog_lookup: LookupState<CatalogLookup>,
    history_lookup: LookupState<HistoryBound>,
    images: images::Images,
    target: Option<ChatTarget>,
    message_target: Option<ChatTarget>,
    notice: Option<slint::SharedString>,
}

#[derive(Clone, Copy)]
struct Anchor {
    y: f32,
    follows: bool,
}

pub(super) struct RetainedChat {
    workspace: String,
    chat: Chat,
    anchor: Anchor,
}

struct Channels {
    first: ChannelPage,
    page: Option<ChannelPage>,
    recent: VecDeque<ChannelEntry>,
}

struct ChannelHistory {
    channel: ChannelEntry,
    history: History,
    anchor: Anchor,
}

impl Catalog {
    fn retain_chat(&mut self, anchor: Anchor) {
        let Some(workspace) = self
            .panes
            .as_ref()
            .and_then(|panes| panes.workspaces.get(self.workspace?))
        else {
            return;
        };
        if self.chat.channels.is_none() {
            return;
        }
        let mut chat = std::mem::take(&mut self.chat);
        chat.watch = WatchState::Stopped;
        chat.cancel_pending_lookups();
        chat.target = None;
        chat.message_target = None;
        chat.notice = None;
        if matches!(
            chat.catalog_lookup,
            LookupState::Failed(CatalogLookup::Target, _)
        ) {
            chat.catalog_lookup = LookupState::Idle;
        }
        if matches!(
            chat.history_lookup,
            LookupState::Failed(HistoryBound::After(_), _)
        ) {
            chat.history_lookup = LookupState::Idle;
        }
        self.retained_chat = Some(RetainedChat {
            workspace: workspace.workspace_id.clone(),
            chat,
            anchor,
        });
    }

    fn take_retained_chat(&mut self, workspace: &str) -> Option<RetainedChat> {
        if self
            .retained_chat
            .as_ref()
            .is_some_and(|c| c.workspace == workspace)
        {
            self.retained_chat.take()
        } else {
            None
        }
    }
}

impl RetainedChat {
    pub(super) fn workspace(&self) -> &str {
        &self.workspace
    }
}

impl Channels {
    fn current(&self) -> &ChannelPage {
        self.page.as_ref().unwrap_or(&self.first)
    }

    fn choices(&self) -> impl Iterator<Item = &ChannelEntry> {
        self.recent.iter().chain(
            self.current()
                .channels
                .iter()
                .filter(|channel| !self.recent.iter().any(|entry| entry.id == channel.id)),
        )
    }

    fn find(&self, id: &str) -> Option<&ChannelEntry> {
        self.choices().find(|channel| channel.id.as_ref() == id)
    }

    fn insert(&mut self, channel: ChannelEntry) {
        for channels in std::iter::once(&mut self.first.channels)
            .chain(self.page.as_mut().map(|page| &mut page.channels))
        {
            if !channels.iter().any(|entry| entry.id == channel.id) {
                channels.push(channel.clone());
                channels.sort_unstable_by(|a, b| channel_order(a).cmp(&channel_order(b)));
            }
        }
    }

    fn visit(&mut self, channel: ChannelEntry) {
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
}

impl Chat {
    #[cfg(test)]
    pub(super) fn target(&self) -> Option<&ChatTarget> {
        self.target.as_ref()
    }

    #[cfg(test)]
    pub(super) fn message_target(&self) -> Option<&ChatTarget> {
        self.message_target.as_ref()
    }

    fn cancel_pending_lookups(&mut self) {
        self.catalog_lookup.cancel_pending();
        self.history_lookup.cancel_pending();
    }

    fn retry(&self) -> Option<(Retry, &slint::SharedString)> {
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

    fn targets_bound(&self, bound: HistoryBound) -> bool {
        matches!(bound, HistoryBound::After(sequence) if self.targets_after(sequence))
    }

    fn clear_obsolete_history_failure(&mut self) -> bool {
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

    pub(super) fn apply_target(&mut self) {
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

    fn switch_to(&mut self, selected: ChannelEntry, anchor: Anchor) -> Option<Anchor> {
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
}

#[derive(Default)]
struct History {
    pages: VecDeque<Rows>,
    older: Option<u64>,
    newer: bool,
    live_tail: u64,
    loaded: bool,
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
            let id = message
                .presentation
                .id
                .as_ref()
                .map(|id| id.as_ref())
                .unwrap_or_default();
            let attachments = message
                .attachments
                .into_iter()
                .enumerate()
                .map(|(slot, attachment)| {
                    let positioned = !id.is_empty()
                        && message
                            .attachment_spans
                            .iter()
                            .any(|span| span.attachment_id == attachment.id);
                    ChatAttachment {
                        glyph: file_glyph(&attachment.name, &attachment.mime_type),
                        id: attachment.id.as_ref().into(),
                        inline_action: if positioned {
                            slint::format!("bkpr-inline:{id}:{slot}")
                        } else {
                            Default::default()
                        },
                        name: attachment.name.into(),
                        description: attachment.description.unwrap_or_default().into(),
                        size: attachment_size(attachment.byte_len).into(),
                        previewable: attachment.previewable,
                        byte_len: i32::try_from(attachment.byte_len).unwrap_or(i32::MAX),
                    }
                })
                .collect::<Vec<_>>();
            let body = chat_markdown_with_attachments(
                &message.text,
                &attachments,
                message.attachment_spans.iter().filter_map(|span| {
                    let attachment = attachments
                        .iter()
                        .find(|attachment| attachment.id.as_str() == span.attachment_id.as_ref())?;
                    (!attachment.inline_action.is_empty()).then_some(AttachmentCaption {
                        range: span.start as usize..span.end as usize,
                        action_key: attachment.inline_action.as_str(),
                        glyph: Some(attachment.glyph.as_str()),
                    })
                }),
            );
            ChatRow {
                id: id.into(),
                author: message.author.into(),
                timestamp: message
                    .presentation
                    .posted_at_ms
                    .and_then(|ms| chrono::DateTime::from_timestamp_millis(i64::try_from(ms).ok()?))
                    .map(|time| {
                        slint::format!(
                            "{}",
                            time.with_timezone(&chrono::Local).format("%b %-d · %H:%M")
                        )
                    })
                    .unwrap_or_default(),
                body,
                intent: match message.presentation.intent {
                    PostIntent::Note => ChatIntent::Note,
                    PostIntent::Report => ChatIntent::Report,
                    PostIntent::Question => ChatIntent::Question,
                },
                reply: message.presentation.reply_to.is_some(),
                source: message.presentation.has_source,
                coordinator: message.presentation.coordinator,
                backend: message.presentation.backend,
                attachments: ModelRc::new(VecModel::from(attachments)),
            }
        }));
    }

    fn page(&self) -> ChatPage {
        ChatPage {
            rows: self.model.clone().into(),
        }
    }

    fn contains_id(&self, id: &str) -> bool {
        !id.is_empty() && self.model.iter().any(|row| row.id.as_str() == id)
    }
}

fn message_bytes(message: &MessageEntry) -> usize {
    message.author.len()
        + message.text.len()
        + message
            .attachments
            .iter()
            .map(|attachment| {
                attachment.id.as_ref().len()
                    + attachment.name.len()
                    + attachment.description.as_ref().map_or(0, String::len)
            })
            .sum::<usize>()
}

fn attachment_size(bytes: u32) -> String {
    let bytes = f64::from(bytes);
    for (unit, divisor) in [
        ("GiB", 1_073_741_824.0),
        ("MiB", 1_048_576.0),
        ("KiB", 1024.0),
    ] {
        if bytes >= divisor {
            return format!("{:.1} {unit}", bytes / divisor);
        }
    }
    format!("{bytes} B")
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
                self.latest(messages, older);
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
            1 if self.newer => Some(HistoryBound::Latest),
            _ => None,
        }
    }

    fn has_bound(&self, bound: HistoryBound) -> bool {
        match bound {
            HistoryBound::Before(sequence) => self.older == Some(sequence),
            HistoryBound::Latest => self.newer,
            HistoryBound::After(_) => false,
        }
    }

    // Returns whether the viewport needs to compensate for a new leading page.
    fn prepend(&mut self, messages: Vec<MessageEntry>, older: Option<u64>) -> bool {
        self.older = older;
        let Some(rows) = Rows::new(messages) else {
            return false;
        };
        if self.pages.len() == HISTORY_PAGES {
            self.pages.pop_back();
            self.newer = true;
        }
        self.pages.push_front(rows);
        true
    }

    fn latest(&mut self, messages: Vec<MessageEntry>, older: Option<u64>) {
        self.loaded = true;
        if messages.is_empty() {
            self.live_tail = 0;
        } else {
            self.observe_live(&messages);
        }
        let last = self.last();
        if messages
            .first()
            .is_some_and(|first| first.sequence <= last.saturating_add(1))
            && messages.last().is_some_and(|end| end.sequence >= last)
            && !self.pages.is_empty()
        {
            self.append(Rows::new(
                messages
                    .into_iter()
                    .skip_while(|message| message.sequence <= last),
            ));
        } else {
            self.pages.clear();
            self.older = older;
            self.pages.extend(Rows::new(messages));
        }
        self.newer = self.last() < self.live_tail;
    }

    fn jump(&mut self, messages: Vec<MessageEntry>, older: Option<u64>, next_after: bool) {
        self.loaded = true;
        self.pages.clear();
        self.older = older;
        self.observe_live(&messages);
        self.pages.extend(Rows::new(messages));
        self.newer = next_after || self.last() < self.live_tail;
    }

    fn complete_latest(
        &mut self,
        messages: Vec<MessageEntry>,
        older: Option<u64>,
        requested_tail: u64,
    ) {
        let last = self.last();
        // The watch can append after the lookup sampled its latest page.
        if (last > requested_tail && messages.last().is_none_or(|post| post.sequence < last))
            || (messages.is_empty() && self.live_tail > requested_tail)
        {
            return;
        }
        self.latest(messages, older);
    }

    fn contains_message(&self, id: &str) -> bool {
        self.pages.iter().any(|rows| rows.contains_id(id))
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
        owner.view.on_dismiss_chat_post_toast(move || {
            if let Some(owner) = weak.upgrade() {
                owner.view.set_chat_post_toast(Default::default());
            }
        });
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
                owner.open_channel_user(&id);
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_page_chat_channels(move || {
            if let Some(owner) = weak.upgrade()
                && owner.view.get_can_connect()
                && owner.page.get() == Page::History
            {
                owner.load_channels(CatalogLookup::Page);
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_read_page(move |direction| {
            if let Some(owner) = weak.upgrade()
                && owner.view.get_can_connect()
                && owner.view.get_chat_live()
                && owner.page.get() == Page::History
            {
                let bound = owner.remotes.borrow().selected().and_then(|catalog| {
                    let chat = &catalog.chat;
                    if matches!(chat.history_lookup, LookupState::Idle) {
                        chat.history.bound(direction)
                    } else {
                        None
                    }
                });
                if let Some(bound) = bound {
                    owner.load_history(bound);
                }
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_retry_chat(move || {
            if let Some(owner) = weak.upgrade()
                && owner.view.get_can_connect()
                && owner.page.get() == Page::History
            {
                owner.retry_chat();
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_preview_attachment(move |channel, post, id| {
            if let Some(owner) = weak.upgrade()
                && owner.is_channel(&channel)
                && owner.view.get_chat_live()
            {
                if let Some(action) = id.strip_prefix(":styled:") {
                    owner.activate_inline_attachment(&post, action);
                } else {
                    owner.preview_attachment(&post, &id, false);
                }
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_open_link(move |channel, url| {
            if let Some(owner) = weak.upgrade() {
                owner.open_external_link(&channel, &url);
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_save_attachment(move |channel, post, id| {
            if let Some(owner) = weak.upgrade()
                && owner.is_channel(&channel)
                && owner.view.get_chat_live()
            {
                owner.save_attachment(&post, &id);
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_attach_chat(move || {
            if let Some(owner) = weak.upgrade() {
                owner.request_attachment_picker();
            }
        });
        let weak = Rc::downgrade(owner);
        owner
            .view
            .on_attachment_picked(move |path, name, mime, error, pick_id| {
                if let Some(owner) = weak.upgrade() {
                    owner.attachment_picked(
                        pick_id,
                        path.to_string(),
                        name.to_string(),
                        mime.to_string(),
                        error.to_string(),
                    );
                }
            });
        Self::bind_chat_images(owner);
        Self::bind_composer(owner);
    }

    /// Bind the native host's OS document picker. The callback runs on the event
    /// thread and must launch the picker without blocking; its result returns through
    /// the window's `attachment-picked` callback with a private readable path.
    pub fn configure_attachment_picker(
        &self,
        launch: impl Fn(i32) -> anyhow::Result<()> + 'static,
    ) {
        self.attachment.borrow_mut().picker = Some(Rc::new(launch));
        self.view.set_chat_attachments_supported(true);
        self.publish_selected_composer();
    }

    pub(super) fn attachment_picker_configured(&self) -> bool {
        self.attachment.borrow().picker.is_some()
    }

    pub(super) fn attachment_pick_pending(&self) -> bool {
        self.attachment.borrow().pending_pick.is_some()
    }

    fn publish_selected_composer(&self) {
        let remotes = self.remotes.borrow();
        if let Some(catalog) = remotes.selected() {
            self.publish_composer(catalog);
        }
    }

    fn attachment_target_current(&self, target: &AttachmentTarget) -> bool {
        if self.page.get() != Page::History {
            return false;
        }
        let remotes = self.remotes.borrow();
        let Some(catalog) = remotes.selected() else {
            return false;
        };
        catalog.row.id.as_str() == target.host
            && Arc::ptr_eq(&catalog.endpoint, &target.endpoint)
            && catalog
                .panes
                .as_ref()
                .is_some_and(|panes| Arc::ptr_eq(panes, &target.panes))
            && catalog.chat.selected.as_ref().is_some_and(|channel| {
                channel.id == target.channel.id
                    && channel.workspace_id == target.channel.workspace_id
                    && channel.can_post
                    && !channel.direct
            })
    }

    fn request_attachment_picker(self: &Rc<Self>) {
        if self.page.get() != Page::History
            || !self.view.get_can_connect()
            || !self.view.get_chat_live()
        {
            return;
        }
        let (target, draft_revision) = {
            let remotes = self.remotes.borrow();
            let Some(catalog) = remotes.selected() else {
                return;
            };
            if catalog.endpoint.identity.uses_visit_password() {
                return;
            }
            let Some(panes) = catalog.panes.clone() else {
                return;
            };
            let Some(channel) = catalog.chat.selected.clone() else {
                return;
            };
            if !channel.can_post || channel.direct {
                return;
            }
            let draft = composer::Target::new(&panes, &channel);
            if !catalog.composer.can_upload(draft) {
                return;
            }
            (
                AttachmentTarget {
                    host: catalog.row.id.to_string(),
                    endpoint: catalog.endpoint.clone(),
                    panes,
                    channel,
                },
                catalog.composer.draft_revision(),
            )
        };
        let caret = self.view.get_chat_caret_byte_offset();
        let (launch, pick_id) = {
            let mut flow = self.attachment.borrow_mut();
            if flow.pending_pick.is_some() || flow.pending_upload.is_some() {
                return;
            }
            let Some(launch) = flow.picker.clone() else {
                return;
            };
            flow.next_pick = flow.next_pick.wrapping_add(1);
            if flow.next_pick == 0 {
                flow.next_pick = 1;
            }
            let pick_id = flow.next_pick;
            flow.pending_pick = Some(PendingPick {
                pick_id,
                target,
                caret,
                draft_revision,
            });
            (launch, pick_id)
        };
        self.publish_selected_composer();
        if let Err(error) = launch(pick_id) {
            let mut flow = self.attachment.borrow_mut();
            if flow
                .pending_pick
                .as_ref()
                .is_some_and(|pending| pending.pick_id == pick_id)
            {
                flow.pending_pick = None;
            }
            drop(flow);
            self.publish_selected_composer();
            self.set_post_status(slint::format!("Could not open file picker: {error:#}"));
        }
    }

    fn attachment_picked(
        self: &Rc<Self>,
        pick_id: i32,
        path: String,
        name: String,
        mime: String,
        error: String,
    ) {
        let pending = {
            let mut flow = self.attachment.borrow_mut();
            match flow.pending_pick.as_ref() {
                Some(pending) if pending.pick_id == pick_id => flow.pending_pick.take(),
                _ => None,
            }
        };
        let Some(PendingPick {
            target,
            caret,
            draft_revision,
            ..
        }) = pending
        else {
            if !path.is_empty() {
                discard_temp(Path::new(&path));
            }
            return;
        };
        if !error.is_empty() {
            if !path.is_empty() {
                discard_temp(Path::new(&path));
            }
            if self.attachment_target_current(&target) {
                self.publish_selected_composer();
                self.set_post_status(slint::format!("Attachment picker failed: {error}"));
            }
            return;
        }
        if path.is_empty() {
            self.publish_selected_composer();
            return;
        }
        if !self.attachment_target_current(&target) {
            discard_temp(Path::new(&path));
            return;
        }
        let name = if name.is_empty() {
            "attachment".to_owned()
        } else {
            name
        };
        let mime = if mime.is_empty() {
            "application/octet-stream".to_owned()
        } else {
            mime
        };
        let stage = {
            let mut remotes = self.remotes.borrow_mut();
            let Some(catalog) = remotes.selected_mut() else {
                discard_temp(Path::new(&path));
                return;
            };
            if self.view.get_chat_draft_edit_unsettled()
                || catalog.composer.draft_revision() != draft_revision
            {
                Err("Draft changed while choosing the attachment; choose it again.".into())
            } else {
                let draft = composer::Target::new(&target.panes, &target.channel);
                catalog
                    .composer
                    .begin_upload(draft, name.clone(), caret, &mime)
                    .map(|(id, after)| {
                        self.restore_composer_text_at(catalog, after, after);
                        id
                    })
            }
        };
        let upload_id = match stage {
            Ok(id) => id,
            Err(error) => {
                discard_temp(Path::new(&path));
                self.publish_selected_composer();
                self.set_post_status(error);
                return;
            }
        };
        self.attachment.borrow_mut().pending_upload = Some(PendingUpload {
            target,
            upload_id,
            temp: RemoveFile(PathBuf::from(path)),
            name,
            mime,
        });
        self.publish_selected_composer();
        self.start_pending_attachment_upload();
    }

    fn start_pending_attachment_upload(self: &Rc<Self>) {
        if self.page.get() != Page::History || !self.view.get_can_connect() {
            return;
        }
        if self.runtime.borrow().chat_upload_busy() {
            return;
        }
        let pending = {
            let mut flow = self.attachment.borrow_mut();
            let current = flow
                .pending_upload
                .as_ref()
                .is_some_and(|pending| self.attachment_target_current(&pending.target));
            if !current {
                let had_pending = flow.pending_upload.take().is_some();
                drop(flow);
                if had_pending {
                    self.publish_selected_composer();
                }
                return;
            }
            flow.pending_upload.take().expect("pending upload checked")
        };
        let still_uploading = {
            let remotes = self.remotes.borrow();
            remotes.selected().is_some_and(|catalog| {
                let (Some(panes), Some(channel)) =
                    (catalog.panes.as_deref(), catalog.chat.selected.as_ref())
                else {
                    return false;
                };
                catalog
                    .composer
                    .is_uploading(composer::Target::new(panes, channel), pending.upload_id)
            })
        };
        if !still_uploading {
            drop(pending);
            self.publish_selected_composer();
            return;
        }
        let path = pending.temp.0.clone();
        let cleanup = pending.temp;
        let target = pending.target.clone();
        let upload_id = pending.upload_id;
        self.attachment.borrow_mut().active_upload = Some((target.clone(), upload_id));
        let endpoint = pending.target.endpoint;
        let panes = pending.target.panes;
        let channel = pending.target.channel;
        let name = pending.name;
        let mime = pending.mime;
        let weak = Rc::downgrade(self);
        let completed_target = target.clone();
        let started = self.runtime.borrow_mut().start_chat_upload(
            move |cancelled| async move {
                let _cleanup = cleanup;
                let key = new_post_key()?;
                upload_channel_file(
                    &endpoint.config,
                    &endpoint.pin,
                    &endpoint.identity,
                    &panes.session,
                    &channel,
                    &path,
                    &name,
                    &mime,
                    key,
                    UPLOAD_DEADLINE,
                    async move {
                        let _ = cancelled.await;
                    },
                )
                .await
            },
            move |result| {
                if let Some(owner) = weak.upgrade() {
                    owner.complete_attachment_upload(completed_target, upload_id, result);
                    owner.start_pending_attachment_upload();
                }
            },
        );
        if let Err(error) = started {
            self.complete_attachment_upload(target, upload_id, Err(error));
        }
    }

    fn complete_attachment_upload(
        self: &Rc<Self>,
        target: AttachmentTarget,
        upload_id: u64,
        result: anyhow::Result<AttachmentDescriptor>,
    ) {
        let mut flow = self.attachment.borrow_mut();
        if flow.active_upload.as_ref().is_some_and(|(active, id)| {
            *id == upload_id
                && active.host == target.host
                && Arc::ptr_eq(&active.endpoint, &target.endpoint)
        }) {
            flow.active_upload = None;
        }
        drop(flow);
        let visible = self.attachment_target_current(&target);
        let authority_changed = result
            .as_ref()
            .err()
            .is_some_and(|error| error.is::<bkpr_foreground_transport::AuthorityChanged>());
        let error = result.as_ref().err().map(|error| format!("{error:#}"));
        let mut remotes = self.remotes.borrow_mut();
        let Some(catalog) = remotes
            .get_mut(&target.host)
            .filter(|catalog| Arc::ptr_eq(&catalog.endpoint, &target.endpoint))
        else {
            return;
        };
        let draft = composer::Target::new(&target.panes, &target.channel);
        if visible
            && !authority_changed
            && self.view.get_chat_draft_edit_unsettled()
            && let Some(error) = error
        {
            catalog
                .composer
                .defer_upload_failure(draft, upload_id, error);
            return;
        }
        let completion = catalog.composer.finish_upload(
            draft,
            upload_id,
            result.map_err(|error| format!("{error:#}")),
        );
        if matches!(completion, composer::UploadCompletion::Stale) {
            return;
        }
        if authority_changed {
            drop(remotes);
            let message = slint::format!(
                "Connection authority changed: {}",
                error.unwrap_or_default()
            );
            if self.is_selected_remote(&target.host) {
                self.selected_authority_failed(message, "");
            } else {
                self.host_failed(&target.host, message, true);
            }
            return;
        }
        if visible {
            if let composer::UploadCompletion::Removed(range) = completion {
                self.restore_composer_after_marker_removal(catalog, range);
            }
            self.publish_composer(catalog);
            if let Some(error) = error {
                self.set_post_status(slint::format!("Attachment upload failed: {error}"));
            }
        }
    }

    fn cancel_composer_upload(&self, host: &str, endpoint: &Arc<EndpointRequest>, id: u64) {
        let same_target = |target: &AttachmentTarget| {
            target.host == host && Arc::ptr_eq(&target.endpoint, endpoint)
        };
        let mut flow = self.attachment.borrow_mut();
        if flow
            .pending_upload
            .as_ref()
            .is_some_and(|pending| pending.upload_id == id && same_target(&pending.target))
        {
            flow.pending_upload = None;
        }
        let active = flow
            .active_upload
            .as_ref()
            .is_some_and(|(target, active_id)| *active_id == id && same_target(target));
        drop(flow);
        if active {
            self.runtime.borrow_mut().stop_chat_upload();
        }
    }

    pub(super) fn cancel_attachment_work(&self, clear_picker: bool) {
        self.runtime.borrow_mut().stop_chat_upload();
        if clear_picker {
            let mut flow = self.attachment.borrow_mut();
            flow.pending_upload.take();
            flow.pending_pick = None;
        }
        if !clear_picker {
            return;
        }
        let mut remotes = self.remotes.borrow_mut();
        if let Some(catalog) = remotes.selected_mut() {
            let selected = catalog
                .panes
                .as_deref()
                .zip(catalog.chat.selected.as_ref())
                .filter(|(_, channel)| {
                    self.view.get_chat_channel_id().as_str() == channel.id.as_ref()
                })
                .map(|(panes, channel)| composer::Target::new(panes, channel));
            let defer = selected.is_some() && self.view.get_chat_draft_edit_unsettled();
            if let Some(range) = catalog.composer.cancel_uploading(selected, defer) {
                self.restore_composer_after_marker_removal(catalog, range);
            }
            self.publish_composer(catalog);
        }
    }

    pub(super) fn resume_pending_attachment_upload(self: &Rc<Self>) {
        self.start_pending_attachment_upload();
    }

    /// Configure an explicit user-facing file export. The directory must be
    /// app-private. `publish` may retain a duplicate of the verified file handle
    /// for a platform worker but must return without copying file contents.
    pub fn configure_attachment_export(
        &self,
        directory: PathBuf,
        publish: impl Fn(&DownloadedAttachment) -> anyhow::Result<()> + 'static,
    ) {
        self.configure_attachment_export_with_observer(
            directory,
            move |_, attachment| publish(attachment),
            NoopObserver,
        );
    }

    /// Configure an explicit user-facing file export and observe its download
    /// lifecycle before platform handoff. `publish` receives the transfer identity
    /// so the platform can continue the same transfer while copying the handled file.
    pub fn configure_attachment_export_with_observer(
        &self,
        directory: PathBuf,
        publish: impl Fn(u64, &DownloadedAttachment) -> anyhow::Result<()> + 'static,
        observer: impl AttachmentExportObserver + 'static,
    ) {
        self.attachment_export.replace(Some(AttachmentExport {
            directory,
            publish: Box::new(publish),
            observer: Arc::new(observer),
        }));
        self.view.set_attachment_export_supported(true);
    }

    fn activate_inline_attachment(self: &Rc<Self>, post: &str, action: &str) {
        if action.is_empty() {
            return;
        }
        let attachment = self.remotes.borrow().selected().and_then(|catalog| {
            let row = catalog
                .chat
                .history
                .pages
                .iter()
                .flat_map(|page| page.model.iter())
                .find(|row| row.id == post)?;
            row.attachments
                .iter()
                .find(|attachment| attachment.inline_action == action)
        });
        if let Some(attachment) = attachment {
            if attachment.previewable {
                self.preview_attachment(post, &attachment.id, true);
            } else {
                self.save_attachment(post, &attachment.id);
            }
        }
    }

    fn attachment_target(
        &self,
        post: &str,
        id: &str,
        preview: bool,
    ) -> Option<(
        Arc<crate::EndpointRequest>,
        Arc<bkpr_foreground_transport::PaneCatalog>,
        ChannelEntry,
    )> {
        let remotes = self.remotes.borrow();
        let catalog = remotes.selected()?;
        let row = catalog
            .chat
            .history
            .pages
            .iter()
            .flat_map(|page| page.model.iter())
            .find(|row| row.id == post)?;
        row.attachments
            .iter()
            .any(|attachment| attachment.id == id && (!preview || attachment.previewable))
            .then_some(())?;
        Some((
            catalog.endpoint.clone(),
            catalog.panes.clone()?,
            catalog.chat.selected.clone()?,
        ))
    }

    fn attachment_name(&self, post: &str, id: &str) -> Option<String> {
        let remotes = self.remotes.borrow();
        let catalog = remotes.selected()?;
        let row = catalog
            .chat
            .history
            .pages
            .iter()
            .flat_map(|page| page.model.iter())
            .find(|row| row.id == post)?;
        row.attachments
            .iter()
            .find(|attachment| attachment.id == id)
            .map(|attachment| attachment.name.as_str().to_owned())
    }

    fn save_attachment(self: &Rc<Self>, post: &str, id: &str) {
        let current = self.view.get_chat_preview();
        if current.saving && current.busy {
            return;
        }
        let Some((directory, observer)) = self
            .attachment_export
            .borrow()
            .as_ref()
            .map(|export| (export.directory.clone(), export.observer.clone()))
        else {
            self.set_post_status("Saving files is not available on this device.".into());
            return;
        };
        let Some((endpoint, panes, channel)) = self.attachment_target(post, id, false) else {
            return;
        };
        let Some(name) = self.attachment_name(post, id) else {
            return;
        };
        let pending = ChatPreview {
            post: post.into(),
            attachment: id.into(),
            busy: true,
            saving: true,
            ..Default::default()
        };
        self.retire_attachment_preview_pin();
        self.view.set_chat_preview(pending.clone());
        let transfer = NEXT_TRANSFER.fetch_add(1, Ordering::Relaxed);
        observer.started(transfer, &name);
        let export = ExportTransfer::new(transfer, observer.clone());
        let progress_observer = observer;
        let attachment = AttachmentId(id.to_owned());
        let weak = Rc::downgrade(self);
        let started = self.runtime.borrow_mut().lookup_chat_attachment(
            move || async move {
                let file = tempfile::tempfile_in(directory)?;
                let attachment = download_attachment_with_progress(
                    &endpoint.config,
                    &endpoint.pin,
                    &endpoint.identity,
                    &panes.session,
                    &channel,
                    attachment,
                    file,
                    Duration::from_secs(600),
                    MAX_ATTACHMENT_BYTES,
                    move |copied, total| {
                        progress_observer.progress(transfer, copied, total);
                    },
                )
                .await?;
                Ok(DownloadedExport {
                    attachment,
                    transfer: export,
                })
            },
            {
                let pending = pending.clone();
                move |result| {
                    if let Some(owner) = weak.upgrade() {
                        owner.complete_attachment_export(pending, result);
                    }
                }
            },
        );
        if let Err(error) = started {
            self.complete_attachment_export(pending, Err(error));
        }
    }

    fn complete_attachment_export(
        &self,
        mut pending: ChatPreview,
        result: anyhow::Result<DownloadedExport>,
    ) {
        if !self.attachment_is_current(&pending) {
            return;
        }
        let exported = result.and_then(|download| {
            let handler = self.attachment_export.borrow();
            let export = handler
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("File export unavailable"))?;
            let transfer = download.transfer.transfer;
            (export.publish)(transfer, &download.attachment)?;
            Ok(download.transfer)
        });
        match exported {
            Ok(transfer) => {
                transfer.hand_off();
                self.view.set_chat_preview(ChatPreview::default());
            }
            Err(error) => {
                pending.busy = false;
                pending.saving = false;
                pending.status = slint::format!("Could not save file: {error:#}");
                let post = pending.post.clone();
                let attachment = pending.attachment.clone();
                self.view.set_chat_preview(pending);
                self.view.invoke_reveal_chat_preview(post, attachment);
            }
        }
    }

    fn attachment_is_current(&self, pending: &ChatPreview) -> bool {
        let current = self.view.get_chat_preview();
        self.view.get_can_connect()
            && self.view.get_chat_live()
            && self.page.get() == Page::History
            && current.post == pending.post
            && current.attachment == pending.attachment
            && current.saving == pending.saving
    }

    fn reader_anchor(&self) -> Anchor {
        Anchor {
            y: self.view.get_chat_anchor(),
            follows: self.view.get_chat_following_latest(),
        }
    }

    pub(super) fn retain_reader(&self) {
        self.retain_chat_images();
        let anchor = self.reader_anchor();
        if let Some(catalog) = self.remotes.borrow_mut().selected_mut() {
            catalog.retain_chat(anchor);
        }
    }

    pub(super) fn pause_reader_watch(&self) -> bool {
        self.clear_attachment_preview();
        self.view.set_chat_live(false);
        self.pause_chat_images();
        let mut borrowed = self.remotes.borrow_mut();
        let Some(catalog) = borrowed.selected_mut() else {
            return false;
        };
        let watch_active = catalog.chat.watch.active();
        let target_search = catalog.chat.target.is_some()
            && catalog.chat.selected.is_none()
            && catalog.chat.catalog_lookup.pending();
        if watch_active {
            catalog.chat.watch = WatchState::Stopped;
        }
        catalog.chat.cancel_pending_lookups();
        self.publish_watch_state(catalog);
        watch_active || target_search
    }

    pub(super) fn pause_channel_catalog(&self) {
        self.page.set(Page::History);
        if let Some(catalog) = self.remotes.borrow_mut().selected_mut() {
            catalog.chat.catalog_lookup =
                LookupState::Failed(CatalogLookup::Initial, "Channel lookup paused.".into());
            self.publish_chat_activity(&catalog.chat);
        }
    }

    fn retry_chat(self: &Rc<Self>) {
        let retry = self
            .remotes
            .borrow()
            .selected()
            .and_then(|catalog| catalog.chat.retry().map(|(retry, _)| retry));
        match retry {
            Some(Retry::Watch) => self.watch_history(),
            Some(Retry::Catalog(CatalogLookup::Target)) => self.resolve_target_channel(),
            Some(Retry::Catalog(lookup)) => self.load_channels(lookup),
            Some(Retry::History(bound)) => self.load_history(bound),
            None => (),
        }
    }

    pub(super) fn resume_reader(self: &Rc<Self>, resume: ResumeChat) {
        match resume {
            ResumeChat::Channels => self.load_channels(CatalogLookup::Initial),
            ResumeChat::Watch => {
                let state = self.remotes.borrow().selected().map(|catalog| {
                    (
                        catalog.chat.channels.is_some(),
                        catalog.chat.watch.active() || catalog.chat.selected.is_some(),
                        catalog.chat.target.is_some(),
                    )
                });
                match state {
                    Some((false, _, _)) => self.load_channels(CatalogLookup::Initial),
                    Some((true, true, _)) => self.watch_history(),
                    Some((true, false, true)) => self.resolve_target_channel(),
                    _ => (),
                }
            }
        }
        self.resume_chat_images();
    }

    fn set_chat_error(&self, message: slint::SharedString, can_retry: bool) {
        self.view.set_chat_error(message);
        self.view.set_chat_can_retry(can_retry);
    }

    pub(super) fn set_post_status(&self, status: slint::SharedString) {
        if !status.is_empty() && !self.view.get_chat_post_toast().is_empty() {
            self.view.set_chat_post_toast(Default::default());
        }
        self.view.set_chat_post_status(status);
    }

    fn show_post_toast(&self, text: slint::SharedString) {
        let serial = self.view.get_chat_post_toast_serial().wrapping_add(1);
        self.view.set_chat_post_toast(text);
        self.view.set_chat_post_toast_serial(serial);
    }

    pub(super) fn clear_reader(&self) {
        self.leave_reader();
        self.clear_reader_projection();
    }

    pub(super) fn leave_reader(&self) {
        self.clear_attachment_preview();
        self.reset_chat_viewer_props();
        self.cancel_post();
        self.cancel_attachment_work(true);
        self.resume_chat.set(None);
        if let Some(catalog) = self.remotes.borrow_mut().selected_mut() {
            catalog.chat = Chat::default();
        }
        self.view.set_reading_chat(false);
    }

    pub(super) fn clear_reader_projection(&self) {
        self.view.set_chat_channels(Default::default());
        self.view.set_chat_channels_action_label("".into());
        self.view.set_chat_history(Default::default());
        self.view.set_chat_inserted(Default::default());
        self.view.set_chat_busy(false);
        self.view.set_chat_channels_busy(false);
        self.view.set_chat_history_busy(false);
        self.view.set_chat_history_failed(false);
        self.view.set_chat_live(false);
        self.view.set_chat_writable(false);
        self.view
            .invoke_restore_chat_draft(Default::default(), -1, -1);
        self.view.set_chat_post_status(Default::default());
        self.view.set_chat_post_toast(Default::default());
        self.view.set_chat_can_send(false);
        self.view.set_chat_can_attach(false);
        self.view.set_chat_draft_files(Default::default());
        self.view.set_chat_can_discard(false);
        self.view.set_chat_cached(false);
        self.set_chat_error("".into(), false);
        self.view.set_chat_channel_id("".into());
        self.view.set_chat_channel(-1);
        self.view.set_chat_target_post("".into());
        self.view.set_chat_session("".into());
        self.view.set_chat_workspace("".into());
        self.view.set_chat_older(false);
        self.view.set_chat_newer(false);
        self.reset_chat_viewer_props();
        self.clear_chat_image_projection();
    }

    fn open_workspace_chat(self: &Rc<Self>) {
        self.open_workspace_chat_target(None);
    }

    pub(super) fn open_workspace_chat_target(self: &Rc<Self>, target: Option<ChatTarget>) {
        let names = self.remotes.borrow().selected().and_then(|c| {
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
        if target.is_some()
            && let Some(catalog) = self.remotes.borrow_mut().selected_mut()
            && catalog
                .retained_chat
                .as_ref()
                .is_some_and(|chat| chat.workspace() == workspace_id)
        {
            catalog.retained_chat = None;
        }
        self.clear_reader();
        if let Some(catalog) = self.remotes.borrow_mut().selected_mut() {
            catalog.chat.target = target;
        }
        self.view.set_chat_session(session);
        self.view.set_chat_workspace(workspace);
        let restored = self.remotes.borrow_mut().selected_mut().and_then(|c| {
            let retained = c.take_retained_chat(&workspace_id)?;
            let selected = retained.chat.selected.is_some();
            c.chat = retained.chat;
            Some((retained.anchor, selected))
        });
        if let Some((anchor, selected)) = restored {
            self.page.set(Page::History);
            self.view.set_reading_chat(true);
            if selected {
                self.show_channel(Some(anchor));
            } else {
                self.publish_channels();
                self.view.set_chat_cached(true);
                self.page.set(Page::LoadingChannels);
                self.load_channels(CatalogLookup::Initial);
            }
            return;
        }
        self.set_loading(Page::LoadingChannels, "Reading workspace channels…");
        self.view.set_reading_chat(true);
        self.load_channels(CatalogLookup::Initial);
    }

    fn load_channels(self: &Rc<Self>, lookup: CatalogLookup) {
        let initial = lookup == CatalogLookup::Initial;
        let selected = self.remotes.borrow().selected().and_then(|c| {
            if c.chat.catalog_lookup.pending() {
                return None;
            }
            let after = if initial {
                None
            } else {
                c.chat.channels.as_ref()?.current().next_after.clone()
            };
            Some((
                c.row.id.clone(),
                c.endpoint.clone(),
                c.panes.clone()?,
                c.workspace?,
                after,
            ))
        });
        let Some((host, endpoint, panes, workspace, after)) = selected else {
            return;
        };
        let first = after.is_none();
        if initial {
            self.page.set(Page::LoadingChannels);
        }
        self.begin_catalog_lookup();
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
            if let Some(owner) = weak.upgrade()
                && owner.is_selected_remote(&host)
            {
                owner.complete_channels(result, first, lookup);
            }
        };
        let result = if initial {
            self.runtime.borrow_mut().lookup(operation, completed)
        } else {
            self.runtime
                .borrow_mut()
                .lookup_chat_catalog(operation, completed)
        };
        if let Err(error) = result {
            self.complete_channels(Err(error), first, lookup);
        }
    }

    fn complete_channels(
        self: &Rc<Self>,
        result: anyhow::Result<ChannelPage>,
        first: bool,
        lookup: CatalogLookup,
    ) {
        if !matches!(self.page.get(), Page::LoadingChannels | Page::History) {
            return;
        }
        self.page.set(Page::History);
        let initial = lookup == CatalogLookup::Initial;
        match result {
            Ok(mut page) => {
                page.channels
                    .sort_unstable_by(|a, b| channel_order(a).cmp(&channel_order(b)));
                enum ChannelsNext {
                    Open(ChannelId),
                    TargetLookup,
                    None,
                }
                let next = {
                    let mut borrowed = self.remotes.borrow_mut();
                    let Some(c) = borrowed.selected_mut() else {
                        return;
                    };
                    if let WatchState::Closed(id) = &c.chat.watch {
                        page.channels.retain(|channel| channel.id != *id);
                    }
                    let default = if initial && c.chat.target.is_none() {
                        page.channels.first().map(|channel| channel.id.clone())
                    } else {
                        None
                    };
                    if first {
                        let recent = c
                            .chat
                            .channels
                            .take()
                            .map(|channels| channels.recent)
                            .unwrap_or_default();
                        c.chat.channels = Some(Channels {
                            first: page,
                            page: None,
                            recent,
                        });
                    } else if let Some(channels) = &mut c.chat.channels {
                        channels.page = Some(page);
                    }
                    if let Some(channels) = &mut c.chat.channels {
                        channels.reconcile_recent();
                    }
                    let next = if let Some(target) = &c.chat.target {
                        if let Some(found) = c
                            .chat
                            .channels
                            .as_ref()
                            .and_then(|channels| channels.find(&target.channel_id))
                        {
                            ChannelsNext::Open(found.id.clone())
                        } else {
                            ChannelsNext::TargetLookup
                        }
                    } else if let Some(id) = default {
                        ChannelsNext::Open(id)
                    } else {
                        ChannelsNext::None
                    };
                    c.chat.catalog_lookup = LookupState::Idle;
                    self.publish_chat_activity(&c.chat);
                    next
                };
                if initial {
                    self.view.set_chat_cached(false);
                }
                self.publish_channels();
                match next {
                    ChannelsNext::Open(id) => self.open_channel(id.as_ref()),
                    ChannelsNext::TargetLookup => self.resolve_target_channel(),
                    ChannelsNext::None => (),
                }
            }
            Err(error) => {
                if !self.retire_changed_chat_authority(&error)
                    && let Some(catalog) = self.remotes.borrow_mut().selected_mut()
                {
                    catalog.chat.catalog_lookup = LookupState::Failed(
                        lookup,
                        slint::format!("Channels unavailable: {error:#}"),
                    );
                    self.publish_chat_activity(&catalog.chat);
                }
            }
        }
    }

    fn resolve_target_channel(self: &Rc<Self>) {
        let selected = self.remotes.borrow().selected().and_then(|catalog| {
            if catalog.chat.catalog_lookup.pending() {
                return None;
            }
            let target = catalog.chat.target.clone()?;
            Some((
                catalog.row.id.clone(),
                catalog.endpoint.clone(),
                catalog.panes.clone()?,
                catalog.workspace?,
                target,
                catalog.chat.channels.is_some(),
                catalog
                    .chat
                    .channels
                    .as_ref()
                    .and_then(|channels| channels.current().next_after.clone()),
            ))
        });
        let Some((host, endpoint, panes, workspace, target, has_catalog, after)) = selected else {
            return;
        };
        if !has_catalog {
            self.load_channels(CatalogLookup::Initial);
            return;
        }
        let Some(after) = after else {
            self.complete_target_channel(&target.channel_id, Ok(None));
            return;
        };
        let Some(workspace_id) = panes
            .workspaces
            .get(workspace)
            .map(|workspace| workspace.workspace_id.clone())
        else {
            return;
        };
        self.begin_catalog_lookup();
        let expected = target.channel_id.clone();
        let lookup_channel = bkpr_protocol::channels::ChannelId(expected.clone());
        let weak = Rc::downgrade(self);
        let completion = expected.clone();
        let result = self.runtime.borrow_mut().lookup_chat_catalog(
            move || async move {
                find_workspace_channel(
                    &endpoint.config,
                    &endpoint.pin,
                    &endpoint.identity,
                    &panes.session,
                    &workspace_id,
                    &lookup_channel,
                    Some(after.clone()),
                    LOOKUP_DEADLINE,
                )
                .await
            },
            move |result| {
                if let Some(owner) = weak.upgrade()
                    && owner.is_selected_remote(&host)
                {
                    owner.complete_target_channel(&completion, result);
                }
            },
        );
        if let Err(error) = result {
            self.complete_target_channel(&expected, Err(error));
        }
    }

    fn complete_target_channel(
        self: &Rc<Self>,
        expected: &str,
        result: anyhow::Result<Option<ChannelEntry>>,
    ) {
        if result
            .as_ref()
            .is_err_and(|error| self.retire_changed_chat_authority(error))
        {
            return;
        }
        let mut borrowed = self.remotes.borrow_mut();
        let Some(c) = borrowed.selected_mut() else {
            return;
        };
        if c.chat
            .target
            .as_ref()
            .is_none_or(|target| target.channel_id != expected)
        {
            return;
        }
        match result {
            Ok(Some(channel)) => {
                if let Some(channels) = &mut c.chat.channels {
                    channels.insert(channel);
                    c.chat.catalog_lookup = LookupState::Idle;
                    self.publish_chat_activity(&c.chat);
                    drop(borrowed);
                    self.publish_channels();
                    self.open_channel(expected);
                } else {
                    c.chat.catalog_lookup = LookupState::Idle;
                    self.publish_chat_activity(&c.chat);
                    drop(borrowed);
                    self.load_channels(CatalogLookup::Initial);
                }
            }
            Ok(None) => {
                c.chat.target = None;
                c.chat.catalog_lookup = LookupState::Idle;
                c.chat.notice = Some("Notification channel is no longer available.".into());
                self.publish_chat_activity(&c.chat);
            }
            Err(error) => {
                c.chat.catalog_lookup = LookupState::Failed(
                    CatalogLookup::Target,
                    slint::format!("Channel lookup failed: {error:#}"),
                );
                self.publish_chat_activity(&c.chat);
            }
        }
    }

    fn publish_channels(&self) {
        let borrowed = self.remotes.borrow();
        let Some(chat) = borrowed.selected().map(|c| &c.chat) else {
            return;
        };
        let Some(channels) = chat.channels.as_ref() else {
            return;
        };
        let len = channels.choices().count();
        let selected = chat.selected.as_ref().and_then(|selected| {
            channels
                .choices()
                .position(|channel| channel.id == selected.id)
        });
        let model = self.view.get_chat_channels();
        if model.row_count() != len
            || model.iter().zip(channels.choices()).any(|(row, channel)| {
                row.id.as_str() != channel.id.as_ref()
                    || row.label.as_str() != channel.name.as_str()
            })
        {
            self.view.set_chat_channels(ModelRc::new(VecModel::from(
                channels
                    .choices()
                    .map(|channel| ChannelChoice {
                        id: channel.id.as_ref().into(),
                        label: channel.name.as_str().into(),
                    })
                    .collect::<Vec<_>>(),
            )));
        }
        self.view
            .set_chat_channel(selected.map_or(-1, |index| index as i32));
        self.view.set_chat_channels_action_label(
            if channels.current().next_after.is_some() {
                "More channels"
            } else if channels.page.is_some() {
                "First channels"
            } else {
                ""
            }
            .into(),
        );
    }

    fn open_channel_user(self: &Rc<Self>, id: &str) {
        if let Some(catalog) = self.remotes.borrow_mut().selected_mut()
            && catalog
                .chat
                .target
                .as_ref()
                .is_some_and(|target| target.channel_id != id)
        {
            catalog.chat.target = None;
            catalog.chat.catalog_lookup = LookupState::Idle;
        }
        self.open_channel(id);
    }

    fn open_channel(self: &Rc<Self>, id: &str) {
        let anchor = self.reader_anchor();
        let restored_anchor = {
            let mut borrowed = self.remotes.borrow_mut();
            let Some(catalog) = borrowed.selected_mut() else {
                return;
            };
            let chat = &mut catalog.chat;
            if chat
                .selected
                .as_ref()
                .is_some_and(|channel| channel.id.as_ref() == id)
            {
                if chat.target.is_some() {
                    chat.notice = None;
                }
                chat.apply_target();
                return;
            }
            let Some(channels) = &mut chat.channels else {
                return;
            };
            let Some(selected) = channels.find(id).cloned() else {
                return;
            };
            channels.visit(selected.clone());
            chat.catalog_lookup = LookupState::Idle;
            chat.history_lookup = LookupState::Idle;
            chat.watch = WatchState::Stopped;
            chat.message_target = None;
            chat.notice = None;
            let restored = chat.switch_to(selected, anchor);
            chat.apply_target();
            restored
        };
        self.view.set_chat_target_post("".into());
        self.runtime.borrow_mut().cancel_chat_lookups();
        self.cancel_attachment_work(true);
        self.clear_attachment_preview();
        self.reset_chat_viewer_props();
        self.clear_chat_images();
        self.show_channel(restored_anchor);
    }

    fn show_channel(self: &Rc<Self>, anchor: Option<Anchor>) {
        self.publish_chat_image_projection();
        self.view.set_chat_post_toast(Default::default());
        let channel_id = {
            let borrowed = self.remotes.borrow();
            let Some(catalog) = borrowed.selected() else {
                return;
            };
            let chat = &catalog.chat;
            let Some(channel) = &chat.selected else {
                return;
            };
            self.view.set_chat_channel_id(channel.id.as_ref().into());
            self.publish_history(&chat.history, false);
            self.publish_history_controls(&chat.history);
            self.restore_composer_text(catalog);
            channel.id.clone()
        };
        self.apply_composer_removals(channel_id.as_ref());
        if let Some(anchor) = anchor {
            self.view
                .invoke_restore_chat_anchor(anchor.y, anchor.follows);
        }
        self.publish_channels();
        self.watch_history();
    }

    fn watch_history(self: &Rc<Self>) {
        let selected = self.remotes.borrow().selected().and_then(|c| {
            Some((
                c.row.id.clone(),
                c.endpoint.clone(),
                c.panes.clone()?,
                c.chat.selected.clone()?,
            ))
        });
        let Some((host, endpoint, panes, channel)) = selected else {
            return;
        };
        let expected = channel.id.clone();
        let finished = expected.clone();
        let completion_host = host.clone();
        if let Some(catalog) = self.remotes.borrow_mut().selected_mut() {
            catalog.chat.watch = WatchState::Opening;
            self.publish_watch_state(catalog);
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
                    && owner.is_selected_remote(&host)
                    && owner.is_channel(expected.as_ref())
                {
                    owner.apply_channel_update(update);
                }
            },
            move |result| {
                if let Some(owner) = completion_owner.upgrade()
                    && owner.is_selected_remote(&completion_host)
                {
                    owner.complete_channel_watch(&finished, result);
                }
            },
        );
        if let Err(error) = started {
            self.watch_failed(error);
        }
    }

    pub(super) fn is_channel(&self, id: &str) -> bool {
        self.view.get_can_connect() && self.is_presented_channel(id)
    }

    fn is_presented_channel(&self, id: &str) -> bool {
        self.page.get() == Page::History && self.view.get_chat_channel_id().as_str() == id
    }

    fn complete_channel_watch(self: &Rc<Self>, id: &ChannelId, result: anyhow::Result<()>) {
        let Err(error) = result else { return };
        if self.page.get() != Page::History || !self.view.get_can_connect() {
            return;
        }
        // The generation-owned task drains Closed before delivering its result.
        let same_channel = self.view.get_chat_channel_id().as_str() == id.as_ref()
            || self.remotes.borrow().selected().is_some_and(
                |catalog| matches!(&catalog.chat.watch, WatchState::Closed(closed) if closed == id),
            );
        if same_channel {
            self.watch_failed(error);
        }
    }

    fn watch_failed(self: &Rc<Self>, error: anyhow::Error) {
        if !self.retire_changed_chat_authority(&error)
            && let Some(catalog) = self.remotes.borrow_mut().selected_mut()
            && catalog.chat.watch.active()
        {
            catalog.chat.watch =
                WatchState::Failed(slint::format!("Live updates stopped: {error:#}"));
            self.publish_watch_state(catalog);
        }
    }

    fn begin_catalog_lookup(&self) {
        if let Some(catalog) = self.remotes.borrow_mut().selected_mut() {
            catalog.chat.catalog_lookup = LookupState::Pending;
            self.publish_chat_activity(&catalog.chat);
        }
    }

    fn begin_history_lookup(&self) {
        if let Some(catalog) = self.remotes.borrow_mut().selected_mut() {
            catalog.chat.history_lookup = LookupState::Pending;
            self.publish_chat_activity(&catalog.chat);
        }
    }

    fn retire_changed_chat_authority(self: &Rc<Self>, error: &anyhow::Error) -> bool {
        if !error.is::<bkpr_foreground_transport::AuthorityChanged>() {
            return false;
        }
        self.selected_authority_failed(
            slint::format!("Connection authority changed: {error:#}"),
            "",
        );
        true
    }

    fn publish_chat_activity(&self, chat: &Chat) {
        let history_busy =
            matches!(chat.watch, WatchState::Opening) || chat.history_lookup.pending();
        let channels_busy = chat.catalog_lookup.pending();
        self.view.set_chat_busy(history_busy || channels_busy);
        self.view.set_chat_history_busy(history_busy);
        self.view.set_chat_channels_busy(channels_busy);
        self.view
            .set_chat_history_failed(matches!(chat.history_lookup, LookupState::Failed(..)));
        let (error, retry) = if let Some((_, error)) = chat.retry() {
            (error.clone(), true)
        } else if let Some(notice) = &chat.notice {
            (notice.clone(), false)
        } else if matches!(chat.watch, WatchState::Closed(_)) {
            ("Channel is no longer available.".into(), false)
        } else {
            (Default::default(), false)
        };
        self.set_chat_error(error, retry);
    }

    fn publish_watch_state(&self, catalog: &Catalog) {
        let live = matches!(catalog.chat.watch, WatchState::Current);
        self.view.set_chat_live(live);
        self.view
            .set_chat_cached(!live && catalog.chat.history.loaded);
        self.publish_chat_activity(&catalog.chat);
        self.publish_composer(catalog);
    }

    fn apply_channel_update(self: &Rc<Self>, update: ChannelUpdate) {
        let mut borrowed = self.remotes.borrow_mut();
        let Some(catalog) = borrowed.selected_mut() else {
            return;
        };
        let chat = &mut catalog.chat;
        let (page, snapshot) = match update {
            ChannelUpdate::Snapshot(page) => (page, true),
            ChannelUpdate::Appended(page) => (page, false),
            ChannelUpdate::Retrying => {
                if matches!(chat.watch, WatchState::Current) {
                    chat.watch = WatchState::Recovering;
                    self.publish_watch_state(catalog);
                }
                return;
            }
            ChannelUpdate::Current => {
                chat.watch = WatchState::Current;
                self.publish_watch_state(catalog);
                return;
            }
            ChannelUpdate::Closed => {
                let Some(closed) = chat.selected.take() else {
                    return;
                };
                self.clear_attachment_preview();
                if let Some(panes) = catalog.panes.as_deref()
                    && catalog.composer.close(panes, &closed)
                {
                    self.runtime.borrow_mut().cancel_chat_post();
                }
                if let Some(channels) = chat.channels.as_mut() {
                    channels.recent.retain(|entry| entry.id != closed.id);
                    channels
                        .first
                        .channels
                        .retain(|channel| channel.id != closed.id);
                    if let Some(page) = channels.page.as_mut() {
                        page.channels.retain(|channel| channel.id != closed.id);
                    }
                }
                self.runtime.borrow_mut().cancel_chat_history();
                chat.watch = WatchState::Closed(closed.id);
                chat.history_lookup = LookupState::Idle;
                chat.history = History::default();
                chat.message_target = None;
                chat.notice = None;
                self.publish_history(&chat.history, false);
                self.publish_history_controls(&chat.history);
                self.restore_composer_text(catalog);
                self.publish_watch_state(catalog);
                drop(borrowed);
                self.reset_chat_viewer_props();
                self.clear_chat_images();
                self.cancel_attachment_work(true);
                self.view.set_chat_post_toast(Default::default());
                self.view.set_chat_channel_id("".into());
                self.view.set_chat_target_post("".into());
                self.publish_channels();
                return;
            }
        };
        let history = &mut chat.history;
        let mut rebuilt = false;
        if snapshot && (history.pages.is_empty() || page.messages.is_empty()) {
            let changed = !history.loaded || !history.pages.is_empty() || !page.messages.is_empty();
            history.latest(page.messages, page.next_before);
            if changed {
                self.publish_history(history, false);
                rebuilt = true;
            }
        } else {
            let follows = !chat.history_lookup.pending() && self.view.get_chat_following_latest();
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
                LiveChange::Replace => {
                    self.publish_history(history, false);
                    rebuilt = true;
                }
            }
        }
        self.publish_history_controls(history);
        let present = rebuilt.then(|| present_posts(history));
        if snapshot && !matches!(chat.watch, WatchState::Current) {
            self.view.set_chat_cached(history.loaded);
        }
        if chat.clear_obsolete_history_failure() {
            self.publish_chat_activity(chat);
        }
        drop(borrowed);
        if let Some(present) = present {
            self.reconcile_chat_images(&present);
            self.rebuild_chat_image_projection();
        } else {
            self.publish_chat_image_visit();
        }
        self.advance_message_target();
    }

    fn advance_message_target(self: &Rc<Self>) {
        let state = {
            let borrowed = self.remotes.borrow();
            let Some(catalog) = borrowed.selected() else {
                return;
            };
            let Some(target) = catalog.chat.message_target.clone() else {
                return;
            };
            let history = &catalog.chat.history;
            let found = history.contains_message(&target.message_id);
            Some((
                target,
                found,
                history.pages.front().map(|rows| rows.first),
                history.pages.back().map(|rows| rows.last),
                history.older,
                matches!(catalog.chat.history_lookup, LookupState::Idle),
                catalog.chat.history_lookup.pending(),
            ))
        };
        let Some((target, found, first, last, older, lookup_idle, lookup_pending)) = state else {
            return;
        };
        if found {
            self.view
                .set_chat_target_post(target.message_id.clone().into());
            if let Some(catalog) = self.remotes.borrow_mut().selected_mut() {
                catalog.chat.message_target = None;
                catalog.chat.notice = None;
                self.publish_chat_activity(&catalog.chat);
            }
            return;
        }
        let Some(first) = first else {
            return;
        };
        if target.sequence < first {
            if older.is_none() {
                self.fail_message_target();
                return;
            }
            if lookup_pending || !lookup_idle {
                return;
            }
            self.load_history(HistoryBound::After(target.sequence.saturating_sub(1)));
            return;
        }
        if target.sequence > last.unwrap_or(0) {
            return;
        }
        self.fail_message_target();
    }

    fn fail_message_target(&self) {
        if let Some(catalog) = self.remotes.borrow_mut().selected_mut() {
            catalog.chat.message_target = None;
            catalog.chat.notice = Some("Notification message is no longer available.".into());
            self.publish_chat_activity(&catalog.chat);
        }
    }

    fn publish_history_controls(&self, history: &History) {
        self.view.set_chat_older(history.older.is_some());
        self.view.set_chat_newer(history.newer);
    }

    fn load_history(self: &Rc<Self>, bound: HistoryBound) {
        let selected = self.remotes.borrow().selected().and_then(|c| {
            if c.chat.history_lookup.pending() {
                return None;
            }
            if matches!(bound, HistoryBound::After(_)) {
                if !c.chat.targets_bound(bound) {
                    return None;
                }
            } else if !c.chat.history.has_bound(bound) {
                return None;
            }
            Some((
                c.row.id.clone(),
                c.endpoint.clone(),
                c.panes.clone()?,
                c.chat.selected.clone()?,
                c.chat.history.last(),
            ))
        });
        let Some((host, endpoint, panes, channel, requested_tail)) = selected else {
            return;
        };
        let expected = channel.id.clone();
        self.begin_history_lookup();
        let weak = Rc::downgrade(self);
        let result = self.runtime.borrow_mut().lookup_chat_history(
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
                if !owner.is_selected_remote(&host) || !owner.is_channel(expected.as_ref()) {
                    return;
                }
                owner.complete_history(result, bound, requested_tail);
            },
        );
        if let Err(error) = result {
            self.complete_history(Err(error), bound, requested_tail);
        }
    }

    fn complete_history(
        self: &Rc<Self>,
        result: anyhow::Result<HistoryPage>,
        bound: HistoryBound,
        requested_tail: u64,
    ) {
        if result
            .as_ref()
            .is_err_and(|error| self.retire_changed_chat_authority(error))
        {
            return;
        }
        let mut borrowed = self.remotes.borrow_mut();
        let Some(chat) = borrowed.selected_mut().map(|c| &mut c.chat) else {
            return;
        };
        chat.history_lookup = LookupState::Idle;
        let present = match result {
            Ok(page) => {
                let inserted = match bound {
                    HistoryBound::Before(_) => (chat.history.has_bound(bound)
                        && chat.history.prepend(page.messages, page.next_before))
                    .then_some(true),
                    HistoryBound::Latest => {
                        chat.history.complete_latest(
                            page.messages,
                            page.next_before,
                            requested_tail,
                        );
                        Some(false)
                    }
                    HistoryBound::After(sequence) => match chat.message_target.clone() {
                        Some(target) if target.sequence == sequence.saturating_add(1) => {
                            let found = page.messages.first().is_some_and(|message| {
                                message.sequence == target.sequence
                                    && message
                                        .presentation
                                        .id
                                        .as_ref()
                                        .is_some_and(|id| id.as_ref() == target.message_id)
                            });
                            if found {
                                chat.history.jump(
                                    page.messages,
                                    page.next_before,
                                    page.next_after.is_some(),
                                );
                                Some(false)
                            } else {
                                chat.message_target = None;
                                chat.notice =
                                    Some("Notification message is no longer available.".into());
                                None
                            }
                        }
                        _ => None,
                    },
                };
                let present = inserted.map(|inserted| {
                    self.publish_history(&chat.history, inserted);
                    present_posts(&chat.history)
                });
                self.publish_history_controls(&chat.history);
                present
            }
            Err(error) if chat.history.has_bound(bound) || chat.targets_bound(bound) => {
                chat.history_lookup =
                    LookupState::Failed(bound, slint::format!("History unavailable: {error:#}"));
                None
            }
            Err(_) => None,
        };
        self.publish_chat_activity(chat);
        drop(borrowed);
        if let Some(present) = present {
            self.reconcile_chat_images(&present);
            self.rebuild_chat_image_projection();
        }
        self.advance_message_target();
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

fn present_posts(history: &History) -> HashSet<String> {
    history
        .pages
        .iter()
        .flat_map(|page| page.model.iter())
        .map(|row| row.id.as_str().to_owned())
        .collect()
}

fn channel_order(channel: &ChannelEntry) -> (u8, &str) {
    let order = match (channel.direct, channel.name.as_str()) {
        (false, "#desk") => 0,
        (false, "#team") => 1,
        (false, "#events" | "events") => 2,
        _ => 3,
    };
    (order, channel.id.as_ref())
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
                presentation: Default::default(),
                attachments: Vec::new(),
                attachment_spans: Vec::new(),
            })
            .collect()
    }

    fn identified_history_page(
        sequences: std::ops::RangeInclusive<u64>,
        next_before: Option<u64>,
    ) -> HistoryPage {
        let mut page = history_page(sequences.clone(), next_before);
        for (offset, message) in sequences.enumerate() {
            let sequence = message;
            let entry = &mut page.messages[offset];
            entry.presentation.id = Some(bkpr_protocol::channels::MessageId(format!(
                "message-{sequence}"
            )));
        }
        page
    }

    fn body(row: ChatRow) -> slint::StyledText {
        row.body.row_data(0).expect("one fixture paragraph").text
    }

    fn expected(text: impl IntoIterator<Item = &'static str>) -> Vec<slint::StyledText> {
        text.into_iter()
            .map(|line| slint::StyledText::from_markdown(line).unwrap())
            .collect()
    }

    fn bodies(history: &History) -> Vec<slint::StyledText> {
        history
            .pages
            .iter()
            .flat_map(|page| page.model.iter().map(body))
            .collect()
    }

    fn selected_chat() -> (Rc<PaneBrowser>, slint::SharedString) {
        let owner = crate::browser::reconnect::tests::browser();
        let (host, _, _) = crate::browser::reconnect::tests::workspace_visit(&owner);
        owner.publish_remotes();
        assert!(owner.select_workspace("workspace"));
        owner.page.set(Page::History);
        owner.view.set_chat_channel_id("desk".into());
        let channel = ChannelEntry {
            workspace_id: "workspace".into(),
            id: bkpr_protocol::channels::ChannelId("desk".into()),
            name: "#desk".into(),
            direct: false,
            can_post: true,
        };
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().expect("selected visit");
            catalog.chat.channels = Some(Channels {
                first: ChannelPage {
                    channels: vec![channel.clone()],
                    next_after: Some(channel.id.clone()),
                },
                page: None,
                recent: VecDeque::new(),
            });
            catalog.chat.selected = Some(channel);
            catalog.chat.watch = WatchState::Opening;
            owner.publish_watch_state(catalog);
        }
        owner.publish_channels();
        (owner, host)
    }

    #[test]
    fn paused_chat_keeps_the_native_draft_commit_but_cannot_submit_it() {
        let (owner, _) = selected_chat();
        owner.view.set_chat_live(true);
        owner.view.set_can_connect(false);
        let committed =
            owner
                .view
                .invoke_edit_chat_draft("desk".into(), "新 candidate".into(), 0, 0, 13, 13);
        assert!(committed.accepted);
        assert_eq!(committed.text, "新 candidate");
        assert!(
            !owner
                .view
                .invoke_edit_chat_draft("team".into(), "late".into(), 0, 0, 4, 4)
                .accepted
        );

        owner.view.invoke_submit_chat_post("desk".into());
        let retained =
            owner
                .view
                .invoke_edit_chat_draft("desk".into(), "new text".into(), 13, 13, 8, 8);
        assert_eq!(retained.text, "new text");
        assert!(retained.accepted);
    }

    fn history_page(
        sequences: std::ops::RangeInclusive<u64>,
        next_before: Option<u64>,
    ) -> HistoryPage {
        let sequence = *sequences.end();
        HistoryPage {
            messages: messages(sequences),
            next_before,
            next_after: None,
            cursor: bkpr_protocol::channels::ChannelCursor {
                channel_id: bkpr_protocol::channels::ChannelId("desk".into()),
                sequence,
            },
        }
    }

    #[test]
    fn refused_watch_keeps_the_transcript_cached_and_retries_the_same_channel() {
        let (owner, host) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Retrying);
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(1..=3, None)));
        let revision = owner.view.get_chat_history_revision();
        assert!(owner.view.get_chat_busy());
        assert!(owner.view.get_chat_cached());
        assert!(!owner.view.get_chat_live());
        assert!(!owner.view.get_chat_can_send());

        owner.apply_channel_update(ChannelUpdate::Current);
        assert!(owner.view.get_chat_live());
        assert!(!owner.view.get_chat_cached());

        owner.watch_failed(anyhow::anyhow!(
            "native request failed: \"channel store busy\""
        ));

        assert!(!owner.view.get_chat_busy());
        assert!(owner.view.get_chat_cached());
        assert!(!owner.view.get_chat_live());
        assert!(!owner.view.get_chat_can_send());
        assert_eq!(owner.view.get_chat_history_revision(), revision);
        assert!(owner.view.get_chat_can_retry());
        assert_eq!(owner.view.get_chat_channel_id().as_str(), "desk");
        assert!(
            owner
                .view
                .get_chat_error()
                .as_str()
                .contains("channel store busy")
        );
        assert_eq!(owner.view.get_connected_hosts().row_count(), 1);
        let remotes = owner.remotes.borrow();
        let catalog = remotes.get(host.as_str()).expect("remote retained");
        assert_eq!(bodies(&catalog.chat.history), expected(["1", "2", "3"]));
    }

    #[test]
    fn focus_resumes_the_watch_after_channel_pagination_failed() {
        let (owner, _) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(1..=3, None)));
        owner.apply_channel_update(ChannelUpdate::Current);
        owner.complete_channels(
            Err(anyhow::anyhow!("catalog unavailable")),
            false,
            CatalogLookup::Page,
        );
        assert!(owner.view.get_chat_can_retry());

        // The headless fixture refuses SSH job scheduling. The resulting notice
        // distinguishes which operation was attempted without reaching a server.
        owner.view.invoke_retry_chat();
        let retry = owner.view.get_chat_error();
        assert!(retry.as_str().starts_with("Channels unavailable:"));
        assert!(!retry.as_str().contains("catalog unavailable"));

        owner.pause_focus();
        assert!(owner.view.get_chat_cached());
        assert!(!owner.view.get_chat_can_send());
        owner.resume_focus();
        assert!(
            owner
                .view
                .get_chat_error()
                .as_str()
                .starts_with("Live updates stopped:")
        );
        assert_eq!(owner.view.get_chat_channel_id().as_str(), "desk");
        assert!(owner.view.get_chat_cached());
        let remotes = owner.remotes.borrow();
        let chat = &remotes.selected().unwrap().chat;
        assert!(matches!(
            chat.catalog_lookup,
            LookupState::Failed(CatalogLookup::Page, _)
        ));
        assert_eq!(bodies(&chat.history), expected(["1", "2", "3"]));
    }

    #[test]
    fn following_history_replaces_a_gap_while_more_channels_is_pending() {
        let (owner, _) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(1..=3, None)));
        owner.apply_channel_update(ChannelUpdate::Current);
        owner.view.invoke_restore_chat_anchor(0.0, true);
        owner.begin_catalog_lookup();
        owner.apply_channel_update(ChannelUpdate::Retrying);
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(10..=12, Some(10))));
        owner.apply_channel_update(ChannelUpdate::Current);

        assert!(!owner.view.get_chat_newer());
        assert_eq!(
            bodies(&owner.remotes.borrow().selected().unwrap().chat.history),
            expected(["10", "11", "12"])
        );
        // Catalog work still owns its pending receipt, but the transcript can page.
        owner.view.invoke_read_page(-1);
        let error = owner.view.get_chat_error();
        assert!(error.as_str().starts_with("History unavailable:"));
        assert!(owner.view.get_chat_channels_busy());
    }

    #[test]
    fn jump_to_latest_retry_disappears_when_live_history_catches_up() {
        let (owner, _) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(1..=3, None)));
        owner.apply_channel_update(ChannelUpdate::Current);
        owner.apply_channel_update(ChannelUpdate::Appended(history_page(5..=5, None)));
        assert!(owner.view.get_chat_newer());
        owner.begin_history_lookup();
        owner.complete_history(
            Err(anyhow::anyhow!("latest page refused")),
            HistoryBound::Latest,
            3,
        );
        assert!(owner.view.get_chat_can_retry());

        owner.apply_channel_update(ChannelUpdate::Appended(history_page(4..=5, None)));
        assert!(!owner.view.get_chat_newer());
        assert!(!owner.view.get_chat_can_retry());
        assert!(owner.view.get_chat_error().is_empty());
        assert_eq!(
            bodies(&owner.remotes.borrow().selected().unwrap().chat.history),
            expected(["1", "2", "3", "4", "5"])
        );
    }

    #[test]
    fn replacing_an_older_bound_keeps_the_independent_catalog_error() {
        let (owner, _) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(3..=4, Some(3))));
        owner.apply_channel_update(ChannelUpdate::Current);
        owner.view.invoke_restore_chat_anchor(0.0, true);
        owner.complete_channels(
            Err(anyhow::anyhow!("catalog refused")),
            false,
            CatalogLookup::Page,
        );
        let catalog_error = owner.view.get_chat_error();
        owner.begin_history_lookup();
        owner.complete_history(
            Err(anyhow::anyhow!("older page refused")),
            HistoryBound::Before(3),
            4,
        );
        let error = owner.view.get_chat_error();
        assert!(error.as_str().contains("older page refused"));

        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(10..=11, Some(10))));
        assert!(owner.view.get_chat_older());
        assert!(owner.view.get_chat_can_retry());
        assert_eq!(owner.view.get_chat_error(), catalog_error);

        owner.view.invoke_read_page(-1);
        let error = owner.view.get_chat_error();
        assert!(error.as_str().starts_with("History unavailable:"));
        assert!(!error.as_str().contains("older page refused"));
    }

    #[test]
    fn more_channels_failure_after_close_retries_the_catalog() {
        let (owner, _) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(1..=3, None)));
        owner.apply_channel_update(ChannelUpdate::Current);
        owner.show_post_toast("Message sent".into());
        owner.begin_catalog_lookup();
        owner.apply_channel_update(ChannelUpdate::Closed);
        assert!(owner.view.get_chat_post_toast().is_empty());
        assert!(owner.view.get_chat_channels_busy());
        assert!(!owner.view.get_chat_can_retry());
        assert_eq!(
            owner.view.get_chat_error().as_str(),
            "Channel is no longer available."
        );

        owner.complete_channels(
            Err(anyhow::anyhow!("catalog refused")),
            false,
            CatalogLookup::Page,
        );
        assert!(owner.view.get_chat_can_retry());
        let error = owner.view.get_chat_error();
        assert!(error.as_str().contains("catalog refused"));
        owner.view.invoke_retry_chat();
        let retry = owner.view.get_chat_error();
        assert!(retry.as_str().starts_with("Channels unavailable:"));
        assert!(!retry.as_str().contains("catalog refused"));
        assert!(owner.view.get_chat_channel_id().is_empty());
        assert_eq!(owner.view.get_chat_channels().row_count(), 0);
    }

    #[test]
    fn paging_after_close_cannot_restore_the_closed_channel() {
        let (owner, _) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(1..=3, None)));
        owner.apply_channel_update(ChannelUpdate::Current);
        let mut page = owner
            .remotes
            .borrow()
            .selected()
            .unwrap()
            .chat
            .channels
            .as_ref()
            .unwrap()
            .first
            .clone();
        page.channels.push(ChannelEntry {
            id: ChannelId("other".into()),
            name: "#other".into(),
            ..page.channels[0].clone()
        });
        owner.begin_catalog_lookup();
        owner.apply_channel_update(ChannelUpdate::Closed);
        owner.complete_channels(Ok(page), true, CatalogLookup::Page);
        let choices = owner.view.get_chat_channels();
        assert_eq!(choices.row_count(), 1);
        assert_eq!(choices.row_data(0).unwrap().id.as_str(), "other");
    }

    #[test]
    fn closed_watch_preserves_typed_authority_loss_for_its_own_channel() {
        let (owner, host) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(1..=3, None)));
        owner.apply_channel_update(ChannelUpdate::Current);
        owner.apply_channel_update(ChannelUpdate::Closed);

        let desk = ChannelId("desk".into());
        owner.complete_channel_watch(&desk, Err(anyhow::anyhow!("end of stream")));
        let other = ChannelId("other".into());
        let lost = || bkpr_foreground_transport::AuthorityChanged("session changed").into();
        owner.complete_channel_watch(&other, Err(lost()));
        assert!(owner.remotes.borrow().get(host.as_str()).is_some());
        assert!(!owner.view.get_chat_can_retry());

        owner.complete_channel_watch(&desk, Err(lost()));
        assert!(owner.remotes.borrow().get(host.as_str()).is_none());
    }

    #[test]
    fn history_retry_keeps_its_direction_while_the_watch_recovers() {
        let (owner, _) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(3..=4, Some(3))));
        owner.apply_channel_update(ChannelUpdate::Current);
        owner.begin_history_lookup();
        owner.apply_channel_update(ChannelUpdate::Retrying);
        owner.complete_history(
            Err(anyhow::anyhow!("older page refused")),
            HistoryBound::Before(3),
            4,
        );

        owner.view.invoke_retry_chat();
        let retry = owner.view.get_chat_error();
        assert!(retry.as_str().starts_with("History unavailable:"));
        assert!(!retry.as_str().contains("older page refused"));
        assert!(owner.view.get_chat_cached());
        assert!(!owner.view.get_chat_can_send());

        owner.apply_channel_update(ChannelUpdate::Current);
        assert!(owner.view.get_chat_live());
        assert!(owner.view.get_chat_can_retry());
        assert_eq!(owner.view.get_chat_error(), retry);
    }

    fn lookup_and_recovery(current_first: bool) {
        let (owner, _) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(3..=4, Some(3))));
        owner.apply_channel_update(ChannelUpdate::Current);
        let draft = "unsent draft";
        let caret = draft.len() as i32;
        owner
            .view
            .invoke_edit_chat_draft("desk".into(), draft.into(), 0, 0, caret, caret);
        assert!(owner.view.get_chat_can_send());

        owner.begin_history_lookup();
        owner.apply_channel_update(ChannelUpdate::Retrying);
        owner.apply_channel_update(ChannelUpdate::Appended(history_page(5..=5, None)));
        assert!(owner.view.get_chat_busy());
        assert!(owner.view.get_chat_cached());
        assert!(!owner.view.get_chat_live());
        assert!(!owner.view.get_chat_can_send());

        let finish_lookup = || {
            owner.complete_history(Ok(history_page(1..=2, None)), HistoryBound::Before(3), 4);
        };
        if current_first {
            owner.apply_channel_update(ChannelUpdate::Appended(history_page(6..=6, None)));
            assert!(!owner.view.get_chat_can_send());
            owner.apply_channel_update(ChannelUpdate::Current);
            assert!(owner.view.get_chat_live());
            assert!(owner.view.get_chat_busy());
            finish_lookup();
        } else {
            finish_lookup();
            assert!(!owner.view.get_chat_busy());
            assert!(owner.view.get_chat_cached());
            owner.apply_channel_update(ChannelUpdate::Appended(history_page(6..=6, None)));
            assert!(!owner.view.get_chat_can_send());
            owner.apply_channel_update(ChannelUpdate::Current);
        }

        assert!(!owner.view.get_chat_busy());
        assert!(!owner.view.get_chat_cached());
        assert!(owner.view.get_chat_can_send());
        let remotes = owner.remotes.borrow();
        assert_eq!(
            bodies(&remotes.selected().unwrap().chat.history),
            expected(["1", "2", "3", "4", "5", "6"])
        );
    }

    #[test]
    fn watch_becoming_current_does_not_finish_a_pending_lookup() {
        lookup_and_recovery(true);
    }

    #[test]
    fn lookup_completion_does_not_make_a_recovering_watch_current() {
        lookup_and_recovery(false);
    }

    #[test]
    fn channel_closure_clears_the_selected_history_and_pending_lookup() {
        let (owner, _) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(1..=3, None)));
        owner.apply_channel_update(ChannelUpdate::Current);
        owner.begin_history_lookup();
        owner.apply_channel_update(ChannelUpdate::Retrying);
        assert_eq!(owner.view.get_chat_channels().row_count(), 1);
        owner.apply_channel_update(ChannelUpdate::Closed);

        assert!(!owner.view.get_chat_busy());
        assert!(!owner.view.get_chat_live());
        assert!(!owner.view.get_chat_cached());
        assert!(!owner.view.get_chat_can_retry());
        assert!(!owner.view.get_chat_can_send());
        assert!(owner.view.get_chat_channel_id().is_empty());
        assert_eq!(owner.view.get_chat_history().row_count(), 0);
        assert_eq!(owner.view.get_chat_channels().row_count(), 0);
        assert_eq!(owner.view.get_connected_hosts().row_count(), 1);
    }

    #[test]
    fn watch_authority_failure_retires_the_visit_during_recovery() {
        let (owner, host) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(1..=3, None)));
        owner.apply_channel_update(ChannelUpdate::Current);
        owner.begin_history_lookup();
        owner.apply_channel_update(ChannelUpdate::Retrying);
        owner.watch_failed(bkpr_foreground_transport::AuthorityChanged("session changed").into());

        assert_eq!(owner.view.get_connected_hosts().row_count(), 0);
        assert_eq!(owner.view.get_chat_history().row_count(), 0);
        assert!(!owner.view.get_chat_busy());
        assert!(!owner.view.get_chat_can_send());
        assert!(owner.remotes.borrow().get(host.as_str()).is_none());
    }

    #[test]
    fn quick_access_stays_put_until_an_overflow_channel_is_opened() {
        let entry = |name: &str| ChannelEntry {
            workspace_id: "workspace".into(),
            id: bkpr_protocol::channels::ChannelId(name.into()),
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

    #[test]
    fn older_prepend_preserves_recent_posts_and_refresh_deduplicates() {
        let mut history = History::default();
        history.latest(messages(5..=7), Some(5));
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(5)));
        assert!(history.prepend(messages(2..=4), Some(2)));
        assert_eq!(bodies(&history), expected(["2", "3", "4", "5", "6", "7"]));
        assert_eq!(history.bound(1), None);

        history.latest(messages(6..=8), Some(6));
        assert_eq!(
            bodies(&history),
            expected(["2", "3", "4", "5", "6", "7", "8"])
        );
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(2)));

        assert!(!history.prepend(Vec::new(), None));
        assert_eq!(history.bound(-1), None);
        assert_eq!(
            bodies(&history),
            expected(["2", "3", "4", "5", "6", "7", "8"])
        );

        history.latest(messages(16..=17), Some(16));
        assert_eq!(bodies(&history), expected(["16", "17"]));
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(16)));
    }

    #[test]
    fn bounded_history_can_move_in_both_directions() {
        let mut history = History::default();
        history.latest(messages(20..=20), Some(20));
        for sequence in (10..20).rev() {
            history.prepend(messages(sequence..=sequence), Some(sequence));
        }
        assert_eq!(history.pages.len(), HISTORY_PAGES);
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(10)));
        assert_eq!(history.bound(1), Some(HistoryBound::Latest));

        history.complete_latest(messages(18..=20), Some(18), 17);
        assert_eq!(history.pages.len(), HISTORY_PAGES);
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(11)));
        assert_eq!(history.bound(1), None);
        assert_eq!(
            bodies(&history),
            expected(["11", "12", "13", "14", "15", "16", "17", "18", "19", "20"]),
        );
    }

    #[test]
    fn live_posts_extend_published_rows_without_replacing_the_history_window() {
        let mut history = History::default();
        history.latest(messages(5..=7), Some(5));
        history.prepend(messages(2..=4), Some(2));
        let latest = history.pages.back().unwrap().page().rows;
        assert_eq!(
            history.apply_live(messages(7..=8), LiveBatch::Delta { more: true }, false),
            LiveChange::None,
        );
        assert_eq!(history.bound(1), Some(HistoryBound::Latest));
        assert_eq!(
            history.apply_live(messages(9..=9), LiveBatch::Delta { more: false }, false),
            LiveChange::None,
        );
        assert_eq!(
            latest.iter().map(body).collect::<Vec<_>>(),
            expected(["5", "6", "7", "8", "9"]),
        );
        assert_eq!(
            bodies(&history),
            expected(["2", "3", "4", "5", "6", "7", "8", "9"])
        );
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(2)));
        assert_eq!(history.bound(1), None);
    }

    #[test]
    fn overflow_preserves_the_reading_window_until_newer_is_requested() {
        let mut history = History::default();
        let tail = LIVE_PAGE_ROWS as u64 + HISTORY_PAGES as u64;
        let latest_first = HISTORY_PAGES as u64 + 1;
        history.latest(messages(latest_first..=tail), Some(latest_first));
        for sequence in (2..latest_first).rev() {
            history.prepend(messages(sequence..=sequence), Some(sequence));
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
        assert_eq!(history.bound(1), Some(HistoryBound::Latest));

        assert_eq!(
            history.apply_live(
                messages(tail + 2..=tail + 2),
                LiveBatch::Delta { more: false },
                false
            ),
            LiveChange::None,
        );
        assert_eq!(bodies(&history), before);
        history.complete_latest(messages(tail + 1..=tail + 2), Some(tail + 1), tail);
        assert_eq!(history.last(), tail + 2);
        assert_eq!(history.bound(1), None);
    }

    #[test]
    fn disjoint_live_snapshot_only_replaces_the_window_when_following() {
        let mut history = History::default();
        history.latest(messages(1..=3), None);
        assert_eq!(
            history.apply_live(
                messages(8..=9),
                LiveBatch::Snapshot { older: Some(8) },
                false
            ),
            LiveChange::None,
        );
        assert_eq!(bodies(&history), expected(["1", "2", "3"]));
        assert_eq!(history.bound(1), Some(HistoryBound::Latest));
        assert_eq!(
            history.apply_live(
                messages(8..=10),
                LiveBatch::Snapshot { older: Some(8) },
                true
            ),
            LiveChange::Replace,
        );
        assert_eq!(bodies(&history), expected(["8", "9", "10"]));
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(8)));
        assert_eq!(history.bound(1), None);
    }

    #[test]
    fn reconnect_merges_an_overlapping_snapshot_without_replacing_cached_rows() {
        let mut history = History::default();
        history.latest(messages(6..=8), Some(6));
        history.prepend(messages(3..=5), Some(3));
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
        assert_eq!(
            bodies(&history),
            expected(["3", "4", "5", "6", "7", "8", "9", "10"])
        );
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(3)));
        assert_eq!(history.bound(1), None);
    }

    #[test]
    fn a_page_requested_before_live_delivery_does_not_duplicate_rows() {
        let mut history = History::default();
        history.latest(messages(1..=3), None);
        history.apply_live(messages(4..=5), LiveBatch::Delta { more: false }, true);
        history.complete_latest(messages(4..=6), Some(4), 3);
        assert_eq!(bodies(&history), expected(["1", "2", "3", "4", "5", "6"]));
    }

    #[test]
    fn a_latest_receipt_cannot_replace_a_newer_live_suffix() {
        let mut history = History::default();
        history.latest(messages(1..=3), None);
        history.apply_live(messages(4..=6), LiveBatch::Delta { more: false }, true);
        let cached = history.pages.front().unwrap().model.clone();

        history.complete_latest(messages(2..=5), Some(2), 3);

        assert!(Rc::ptr_eq(&cached, &history.pages.front().unwrap().model));
        assert_eq!(bodies(&history), expected(["1", "2", "3", "4", "5", "6"]));
        assert_eq!(history.bound(1), None);
    }

    #[derive(Default)]
    struct Recorded(std::sync::Mutex<Vec<String>>);

    impl AttachmentExportObserver for Recorded {
        fn started(&self, transfer: u64, name: &str) {
            self.0
                .lock()
                .unwrap()
                .push(format!("started:{transfer}:{name}"));
        }

        fn progress(&self, transfer: u64, copied: u64, total: u64) {
            self.0
                .lock()
                .unwrap()
                .push(format!("progress:{transfer}:{copied}/{total}"));
        }

        fn ended(&self, transfer: u64) {
            self.0.lock().unwrap().push(format!("ended:{transfer}"));
        }
    }

    #[test]
    fn file_export_failure_surfaces_inline_status_without_retiring_chat() {
        let (owner, _) = selected_chat();
        owner.view.set_chat_live(true);
        let pending = ChatPreview {
            post: "export-post".into(),
            attachment: "report".into(),
            busy: true,
            saving: true,
            ..Default::default()
        };
        owner.view.set_chat_preview(pending.clone());
        owner.complete_attachment_export(pending, Err(anyhow::anyhow!("disk full")));
        let failed = owner.view.get_chat_preview();
        assert_eq!(failed.status.as_str(), "Could not save file: disk full");
        assert!(!failed.busy && !failed.saving);
        assert_eq!(failed.post.as_str(), "export-post");
        assert_eq!(failed.attachment.as_str(), "report");
        assert!(owner.view.get_chat_live());
    }

    #[test]
    fn file_caption_reports_an_unavailable_export_without_retiring_chat() {
        use bkpr_foreground_transport::{ChannelAttachmentSpan, MessageAttachment};
        use bkpr_protocol::channels::MessageId;

        let (owner, _) = selected_chat();
        let id = AttachmentId("report".into());
        let mut post = messages(1..=1).pop().unwrap();
        post.text = "[File 1]".into();
        post.presentation.id = Some(MessageId("export-post".into()));
        post.attachments.push(MessageAttachment {
            id: id.clone(),
            name: "report.txt".into(),
            description: None,
            mime_type: "text/plain".into(),
            byte_len: 4,
            previewable: false,
        });
        post.attachment_spans.push(ChannelAttachmentSpan {
            start: 0,
            end: 8,
            attachment_id: id,
        });
        {
            let mut remotes = owner.remotes.borrow_mut();
            remotes
                .selected_mut()
                .unwrap()
                .chat
                .history
                .latest(vec![post], None);
        }
        owner.view.set_chat_live(true);
        owner.view.invoke_preview_attachment(
            "desk".into(),
            "export-post".into(),
            ":styled:bkpr-inline:export-post:0".into(),
        );
        assert_eq!(
            owner.view.get_chat_post_status().as_str(),
            "Saving files is not available on this device."
        );
        assert!(owner.view.get_chat_live());
    }

    #[test]
    fn external_links_validate_and_open_only_from_the_presented_channel() {
        let (owner, _) = selected_chat();
        let opened = Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let capture = opened.clone();
        owner.configure_external_links(move |url| {
            capture.borrow_mut().push(url.to_owned());
            Ok(())
        });
        owner.view.invoke_open_link(
            "desk".into(),
            "https://example.test/checks/303?view=1".into(),
        );
        assert_eq!(
            opened.borrow().as_slice(),
            ["https://example.test/checks/303?view=1"]
        );
        owner
            .view
            .invoke_open_link("team".into(), "https://example.test/other".into());
        for target in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "content://com.example/file",
            "mailto:someone@example.test",
            "bkpr-inline:export-post:0",
            "https://example.test/a\nb",
            "https:///missing-host",
        ] {
            owner.view.invoke_open_link("desk".into(), target.into());
        }
        assert_eq!(
            opened.borrow().as_slice(),
            ["https://example.test/checks/303?view=1"]
        );
        owner.view.set_backend_prompt_open(true);
        owner
            .view
            .invoke_open_link("desk".into(), "https://example.test/prompt".into());
        assert_eq!(
            opened.borrow().as_slice(),
            ["https://example.test/checks/303?view=1"]
        );
    }

    #[test]
    fn export_transfer_observes_end_only_before_handoff() {
        let observer = Arc::new(Recorded::default());
        let transfer = ExportTransfer::new(7, observer.clone());
        drop(transfer);
        assert_eq!(*observer.0.lock().unwrap(), ["ended:7"]);

        let transfer = ExportTransfer::new(8, observer.clone());
        transfer.hand_off();
        assert_eq!(*observer.0.lock().unwrap(), ["ended:7"]);
    }

    #[test]
    fn applied_chat_target_keeps_message_identity_after_channel_selection() {
        let mut chat = Chat::default();
        let target = ChatTarget {
            channel_id: "channel".into(),
            message_id: "message".into(),
            sequence: 3,
        };
        chat.target = Some(target.clone());
        chat.selected = Some(ChannelEntry {
            workspace_id: "workspace".into(),
            id: ChannelId("channel".into()),
            name: "#desk".into(),
            direct: false,
            can_post: true,
        });
        chat.apply_target();
        assert!(chat.target.is_none());
        assert_eq!(chat.message_target(), Some(&target));
    }

    #[test]
    fn notification_target_selects_its_channel() {
        let owner = super::super::reconnect::tests::browser();
        let (_host, _endpoint, _panes) = super::super::reconnect::tests::workspace_visit(&owner);
        assert!(owner.select_workspace("workspace"));
        owner.page.set(Page::LoadingChannels);
        let other = ChannelEntry {
            workspace_id: "workspace".into(),
            id: ChannelId("other".into()),
            name: "#other".into(),
            direct: false,
            can_post: true,
        };
        let target = ChannelEntry {
            workspace_id: "workspace".into(),
            id: ChannelId("target".into()),
            name: "#zebra".into(),
            direct: false,
            can_post: true,
        };
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().unwrap();
            catalog.chat.target = Some(ChatTarget {
                channel_id: "target".into(),
                message_id: "message".into(),
                sequence: 9,
            });
        }
        owner.complete_channels(
            Ok(ChannelPage {
                channels: vec![other.clone(), target],
                next_after: None,
            }),
            true,
            CatalogLookup::Initial,
        );
        assert_eq!(owner.view.get_chat_channel_id().as_str(), "target");
        {
            let remotes = owner.remotes.borrow();
            let chat = &remotes.selected().unwrap().chat;
            assert!(chat.target().is_none());
            assert_eq!(
                chat.message_target()
                    .map(|target| target.message_id.as_str()),
                Some("message")
            );
        }
        owner.suspend();
    }

    #[test]
    fn notification_message_target_reveals_present_and_reports_missing_messages() {
        let (owner, _host) = selected_chat();
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().unwrap();
            catalog.chat.message_target = Some(ChatTarget {
                channel_id: "desk".into(),
                message_id: "message-2".into(),
                sequence: 2,
            });
        }
        owner.apply_channel_update(ChannelUpdate::Snapshot(identified_history_page(
            1..=3,
            None,
        )));
        assert_eq!(owner.view.get_chat_target_post().as_str(), "message-2");
        {
            let remotes = owner.remotes.borrow();
            assert!(remotes.selected().unwrap().chat.message_target().is_none());
        }

        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().unwrap();
            catalog.chat.message_target = Some(ChatTarget {
                channel_id: "desk".into(),
                message_id: "message-missing".into(),
                sequence: 2,
            });
        }
        owner.apply_channel_update(ChannelUpdate::Snapshot(identified_history_page(
            1..=3,
            None,
        )));
        owner.apply_channel_update(ChannelUpdate::Current);
        assert!(
            owner
                .view
                .get_chat_error()
                .as_str()
                .contains("no longer available")
        );
        assert!(!owner.view.get_chat_can_retry());
        {
            let remotes = owner.remotes.borrow();
            assert!(remotes.selected().unwrap().chat.message_target().is_none());
        }
        owner.suspend();
    }

    #[test]
    fn notification_message_target_jumps_directly_to_the_anchored_history_window() {
        let (owner, _host) = selected_chat();
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().unwrap();
            catalog.chat.message_target = Some(ChatTarget {
                channel_id: "desk".into(),
                message_id: "message-2".into(),
                sequence: 2,
            });
        }
        owner.apply_channel_update(ChannelUpdate::Snapshot(identified_history_page(
            5..=6,
            Some(5),
        )));
        // The headless fixture cannot schedule the anchored read; its refused
        // completion must be the exact After(target - 1) lookup, not a walk
        // through every older page.
        {
            let remotes = owner.remotes.borrow();
            let chat = &remotes.selected().unwrap().chat;
            assert!(matches!(
                chat.history_lookup,
                LookupState::Failed(HistoryBound::After(1), _)
            ));
        }
        let page = identified_history_page(2..=4, Some(2));
        owner.complete_history(Ok(page), HistoryBound::After(1), 6);
        assert_eq!(owner.view.get_chat_target_post().as_str(), "message-2");
        {
            let remotes = owner.remotes.borrow();
            let chat = &remotes.selected().unwrap().chat;
            assert!(chat.message_target().is_none());
            assert_eq!(bodies(&chat.history), expected(["2", "3", "4"]));
            assert_eq!(chat.history.older, Some(2));
        }
        owner.suspend();
    }

    #[test]
    fn back_clears_notification_targeting_before_retaining_the_chat() {
        let (owner, _) = selected_chat();
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().unwrap();
            catalog.chat.target = Some(ChatTarget {
                channel_id: "target".into(),
                message_id: "message".into(),
                sequence: 9,
            });
            catalog.chat.message_target = Some(ChatTarget {
                channel_id: "desk".into(),
                message_id: "message-2".into(),
                sequence: 2,
            });
            catalog.chat.catalog_lookup =
                LookupState::Failed(CatalogLookup::Target, "paused".into());
            catalog.chat.history_lookup =
                LookupState::Failed(HistoryBound::After(1), "history unavailable".into());
        }
        owner.retain_reader();
        owner.open_workspace_chat_target(None);
        let remotes = owner.remotes.borrow();
        let chat = &remotes.selected().unwrap().chat;
        assert!(chat.target().is_none());
        assert!(chat.message_target().is_none());
        assert!(matches!(chat.catalog_lookup, LookupState::Idle));
        assert!(matches!(chat.history_lookup, LookupState::Idle));
        assert_eq!(chat.selected.as_ref().map(|c| c.id.as_ref()), Some("desk"));
    }

    #[test]
    fn notification_target_authority_loss_retires_the_visit() {
        let (owner, host) = selected_chat();
        owner.complete_target_channel(
            "target",
            Err(bkpr_foreground_transport::AuthorityChanged("session changed").into()),
        );
        assert!(owner.remotes.borrow().get(host.as_str()).is_none());
        assert_eq!(owner.view.get_connected_hosts().row_count(), 0);
        assert!(!owner.view.get_chat_busy());
    }

    #[test]
    fn repeated_pauses_during_initial_channel_loading_preserve_the_catalog_resume() {
        let owner = super::super::reconnect::tests::browser();
        let (_host, _endpoint, _panes) = super::super::reconnect::tests::workspace_visit(&owner);
        assert!(owner.select_workspace("workspace"));
        owner.page.set(Page::LoadingChannels);
        let target = ChannelEntry {
            workspace_id: "workspace".into(),
            id: ChannelId("target".into()),
            name: "#target".into(),
            direct: false,
            can_post: true,
        };
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().unwrap();
            catalog.chat.catalog_lookup = LookupState::Pending;
            catalog.chat.target = Some(ChatTarget {
                channel_id: "target".into(),
                message_id: "message".into(),
                sequence: 9,
            });
        }
        owner.pause_focus();
        assert!(matches!(
            owner.resume_chat.get(),
            Some(ResumeChat::Channels)
        ));
        owner.pause_focus();
        assert!(matches!(
            owner.resume_chat.get(),
            Some(ResumeChat::Channels)
        ));
        assert!(owner.page.get() == Page::History);

        owner.resume_focus();
        assert!(
            matches!(
                owner
                    .remotes
                    .borrow()
                    .selected()
                    .unwrap()
                    .chat
                    .catalog_lookup,
                LookupState::Failed(CatalogLookup::Initial, _)
            ),
            "resume must restart the initial catalog lookup while no catalog exists"
        );
        owner.complete_channels(
            Ok(ChannelPage {
                channels: vec![target],
                next_after: None,
            }),
            true,
            CatalogLookup::Initial,
        );
        assert_eq!(owner.view.get_chat_channel_id().as_str(), "target");
        {
            let remotes = owner.remotes.borrow();
            let chat = &remotes.selected().unwrap().chat;
            assert!(chat.target().is_none());
            assert_eq!(
                chat.message_target()
                    .map(|target| target.message_id.as_str()),
                Some("message")
            );
        }
        owner.suspend();
    }

    #[test]
    fn notification_target_resolves_off_page_channels_and_clears_on_user_choice() {
        let owner = super::super::reconnect::tests::browser();
        let (_host, _endpoint, _panes) = super::super::reconnect::tests::workspace_visit(&owner);
        assert!(owner.select_workspace("workspace"));
        owner.page.set(Page::LoadingChannels);
        let other = ChannelEntry {
            workspace_id: "workspace".into(),
            id: ChannelId("other".into()),
            name: "#other".into(),
            direct: false,
            can_post: true,
        };
        let target = ChannelEntry {
            workspace_id: "workspace".into(),
            id: ChannelId("target".into()),
            name: "#desk".into(),
            direct: false,
            can_post: true,
        };
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().unwrap();
            catalog.chat.target = Some(ChatTarget {
                channel_id: "target".into(),
                message_id: "message".into(),
                sequence: 9,
            });
        }
        // First page omits the target; the headless lookup fails synchronously
        // and leaves the target armed for the exact completion.
        owner.complete_channels(
            Ok(ChannelPage {
                channels: vec![other.clone()],
                next_after: Some(other.id.clone()),
            }),
            true,
            CatalogLookup::Initial,
        );
        assert!(matches!(
            owner
                .remotes
                .borrow()
                .selected()
                .unwrap()
                .chat
                .catalog_lookup,
            LookupState::Failed(CatalogLookup::Target, _)
        ));
        owner.complete_target_channel("target", Ok(Some(target.clone())));
        assert_eq!(owner.view.get_chat_channel_id().as_str(), "target");
        assert!(
            owner
                .remotes
                .borrow()
                .selected()
                .unwrap()
                .chat
                .target()
                .is_none()
        );
        owner.open_channel_user("other");
        assert_eq!(owner.view.get_chat_channel_id().as_str(), "other");

        // An explicit user choice during a pending target cancels that target.
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().unwrap();
            catalog.chat.target = Some(ChatTarget {
                channel_id: "target".into(),
                message_id: "message".into(),
                sequence: 9,
            });
        }
        owner.open_channel_user("other");
        assert!(
            owner
                .remotes
                .borrow()
                .selected()
                .unwrap()
                .chat
                .target()
                .is_none()
        );
        owner.suspend();
    }

    #[test]
    fn notification_target_lookup_resumes_after_focus_loss() {
        let owner = super::super::reconnect::tests::browser();
        let (_host, _endpoint, _panes) = super::super::reconnect::tests::workspace_visit(&owner);
        assert!(owner.select_workspace("workspace"));
        owner.page.set(Page::History);
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().unwrap();
            catalog.chat.channels = Some(Channels {
                first: ChannelPage {
                    channels: Vec::new(),
                    next_after: Some(ChannelId("after".into())),
                },
                page: None,
                recent: VecDeque::new(),
            });
            catalog.chat.target = Some(ChatTarget {
                channel_id: "target".into(),
                message_id: "message".into(),
                sequence: 9,
            });
            catalog.chat.catalog_lookup = LookupState::Pending;
        }
        owner.pause_focus();
        assert!(
            owner
                .remotes
                .borrow()
                .selected()
                .unwrap()
                .chat
                .target()
                .is_some()
        );
        owner.resume_focus();
        assert!(matches!(
            owner
                .remotes
                .borrow()
                .selected()
                .unwrap()
                .chat
                .catalog_lookup,
            LookupState::Failed(CatalogLookup::Target, _)
        ));
        owner.suspend();
    }

    #[test]
    fn notification_target_missing_exact_channel_reports_error() {
        let owner = super::super::reconnect::tests::browser();
        let (_host, _endpoint, _panes) = super::super::reconnect::tests::workspace_visit(&owner);
        assert!(owner.select_workspace("workspace"));
        owner.page.set(Page::History);
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().unwrap();
            catalog.chat.target = Some(ChatTarget {
                channel_id: "missing".into(),
                message_id: "message".into(),
                sequence: 9,
            });
        }
        owner.complete_target_channel("missing", Ok(None));
        assert!(
            owner
                .view
                .get_chat_error()
                .as_str()
                .contains("channel is no longer available")
        );
        assert!(
            owner
                .remotes
                .borrow()
                .selected()
                .unwrap()
                .chat
                .target()
                .is_none()
        );
        owner.suspend();
    }
}
