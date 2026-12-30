//! The bounded window of channel history a chat shows, and the projection of its posts.

use crate::chat_markdown::{
    AttachmentCaption, ChatAttachment, ChatBlock, InlineText, MentionLabel,
    chat_markdown_with_annotations,
};
use bkpr_foreground_transport::{
    AuthorIdentity, ChannelEntry, HistoryBound, MessageEntry, MessageRecipient, PostIntent,
};
use bkpr_protocol::channels::{AttachmentDescriptor, Participant, ParticipantId};
use bkpr_widget_client::is_widget;
use chrono::{DateTime, Local};
use std::collections::VecDeque;

/// Pages a window holds before it drops the far end.
pub const HISTORY_PAGES: usize = 8;
/// Posts a page takes from live delivery before the next one starts.
pub const LIVE_PAGE_ROWS: usize = 64;
const LIVE_PAGE_BYTES: usize = 256 * 1024;

/// One attachment of a post.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PostAttachment {
    /// Attachment ID.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Sender description, or empty.
    pub description: String,
    /// Human size such as `676 B`.
    pub size: String,
    /// Exact size.
    pub byte_len: u32,
    /// File-type glyph from the Nerd Font.
    pub glyph: String,
    /// Whether a thumbnail and preview exist.
    pub previewable: bool,
    /// The posted descriptor, for a widget to be compared with.
    pub posted: AttachmentDescriptor,
    /// Link key of the attachment's caption in the body, or empty without one.
    pub inline_action: String,
}

/// One post, ready to show.
#[derive(Clone, Debug, PartialEq)]
pub struct Post<T> {
    /// Channel sequence.
    pub sequence: u64,
    /// Message ID, or empty from an older server.
    pub id: String,
    /// Author's display name at commit.
    pub author: String,
    /// Authenticated participant and optional historical harness, independent of the name.
    pub author_identity: Option<AuthorIdentity>,
    /// Commit timestamp in the viewer's time zone.
    pub timestamp: Option<DateTime<Local>>,
    /// Intent tag.
    pub intent: PostIntent,
    /// Whether it replies to another post.
    pub reply: bool,
    /// Whether it carries a source.
    pub source: bool,
    /// Whether the workspace Coordinator posted it.
    pub coordinator: bool,
    /// Committed targets of the message, independent of body, intent and delivery.
    pub recipients: Vec<MessageRecipient>,
    /// Who the mentions in `body` name, in body order. Slot `n` is what [`mention_slot`] finds in
    /// the key of a mention.
    pub mentions: Vec<Participant>,
    /// Markdown blocks.
    pub body: Vec<ChatBlock<T>>,
    /// Attachments in post order.
    pub attachments: Vec<PostAttachment>,
}

const MENTION_KEY: &str = "bkpr-mention:";

/// Which of [`Post::mentions`] the link `key` of a body names, if it is a mention.
pub fn mention_slot(key: &str) -> Option<usize> {
    key.strip_prefix(MENTION_KEY)?.parse().ok()
}

impl<T> Post<T> {
    /// The addressed line, using a stamped name before any exact live member name or the ID.
    pub fn recipient_line<'a>(
        &self,
        mut name_of: impl FnMut(&ParticipantId) -> Option<&'a str>,
    ) -> Option<String> {
        if self.recipients.is_empty() {
            return None;
        }
        let mut line = String::from("Addressed: ");
        for (index, recipient) in self.recipients.iter().enumerate() {
            if index != 0 {
                line.push_str(", ");
            }
            if recipient.coordinator {
                line.push_str("@coordinator (");
            }
            let name = recipient
                .name_at_commit
                .as_deref()
                .or_else(|| name_of(&recipient.id))
                .unwrap_or(recipient.id.as_ref());
            line.extend(name.chars().filter(|character| !character.is_control()));
            if recipient.coordinator {
                line.push(')');
            }
        }
        Some(line)
    }
}

impl<T: InlineText> From<MessageEntry> for Post<T> {
    fn from(message: MessageEntry) -> Self {
        let id = message
            .presentation
            .id
            .as_ref()
            .map(|id| id.as_ref().to_owned())
            .unwrap_or_default();
        let attachments: Vec<_> = message
            .attachments
            .into_iter()
            .enumerate()
            .map(|(slot, attachment)| {
                let positioned = !id.is_empty()
                    && message
                        .attachment_spans
                        .iter()
                        .any(|span| span.attachment_id == attachment.id);
                PostAttachment {
                    glyph: file_glyph(&attachment.name, &attachment.mime_type),
                    id: attachment.id.as_ref().to_owned(),
                    inline_action: if positioned {
                        format!("bkpr-inline:{id}:{slot}")
                    } else {
                        String::new()
                    },
                    name: attachment.name,
                    description: attachment.description.unwrap_or_default(),
                    size: attachment_size(attachment.byte_len),
                    previewable: attachment.previewable,
                    byte_len: attachment.byte_len,
                    posted: attachment.posted,
                }
            })
            .collect();
        let projected: Vec<_> = attachments
            .iter()
            .map(|attachment| ChatAttachment {
                id: attachment.id.clone(),
                name: attachment.name.clone(),
                description: attachment.description.clone(),
                previewable: attachment.previewable,
                widget: is_widget(&attachment.posted),
            })
            .collect();
        let mention_keys: Vec<_> = (0..message.mention_spans.len())
            .map(|slot| format!("{MENTION_KEY}{slot}"))
            .collect();
        let body = chat_markdown_with_annotations(
            &message.text,
            &projected,
            message.attachment_spans.iter().filter_map(|span| {
                let attachment = attachments
                    .iter()
                    .find(|attachment| attachment.id == span.attachment_id.as_ref())?;
                (!attachment.inline_action.is_empty()).then_some(AttachmentCaption {
                    range: span.start as usize..span.end as usize,
                    action_key: attachment.inline_action.as_str(),
                    glyph: Some(attachment.glyph.as_str()),
                })
            }),
            (message.mention_spans.iter().zip(&mention_keys)).map(|(span, key)| MentionLabel {
                range: span.start as usize..span.end as usize,
                key,
            }),
        );
        Self {
            sequence: message.sequence,
            id,
            author: message.author,
            author_identity: message.presentation.author_identity,
            timestamp: message
                .presentation
                .posted_at_ms
                .and_then(|ms| DateTime::from_timestamp_millis(i64::try_from(ms).ok()?))
                .map(|time| time.with_timezone(&Local)),
            intent: message.presentation.intent,
            reply: message.presentation.reply_to.is_some(),
            source: message.presentation.has_source,
            coordinator: message.presentation.coordinator,
            recipients: message.presentation.recipients,
            mentions: message
                .mention_spans
                .into_iter()
                .map(|span| span.participant)
                .collect(),
            body,
            attachments,
        }
    }
}

/// The Nerd Font glyph of a file.
pub fn file_glyph(name: &str, mime: &str) -> String {
    bkpr_file_icons::resolve(name, mime).glyph.to_string()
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

/// Order of channel choices: `#desk`, `#team`, then the others by ID.
pub fn channel_order(channel: &ChannelEntry) -> (u8, &str) {
    let order = match (channel.direct, channel.name.as_str()) {
        (false, "#desk") => 0,
        (false, "#team") => 1,
        (false, "#events" | "events") => 2,
        _ => 3,
    };
    (order, channel.id.as_ref())
}

/// A front end's growing list of shown posts.
pub trait PostRows: Default {
    /// Append posts in channel order.
    fn extend(&mut self, messages: impl Iterator<Item = MessageEntry>);
    /// Number of posts.
    fn count(&self) -> usize;
}

impl<T: InlineText> PostRows for Vec<Post<T>> {
    fn extend(&mut self, messages: impl Iterator<Item = MessageEntry>) {
        Extend::extend(self, messages.map(Post::from));
    }

    fn count(&self) -> usize {
        self.len()
    }
}

/// The posts around the reader: contiguous pages, and what exists beyond either end.
#[derive(Default)]
pub struct History<R> {
    /// Pages in channel order.
    pub pages: VecDeque<Page<R>>,
    /// Cursor for posts before the window.
    pub older: Option<u64>,
    /// Whether posts exist after the window.
    pub newer: bool,
    /// Whether the channel was read at least once.
    pub loaded: bool,
    live_tail: u64,
}

/// One run of consecutive posts.
pub struct Page<R> {
    /// First sequence.
    pub first: u64,
    /// Last sequence.
    pub last: u64,
    /// The front end's rows.
    pub rows: R,
    text_bytes: usize,
}

impl<R: PostRows> Page<R> {
    fn new(messages: impl IntoIterator<Item = MessageEntry>) -> Option<Self> {
        let mut messages = messages.into_iter();
        let first = messages.next()?;
        let sequence = first.sequence;
        let mut page = Self {
            first: sequence,
            last: sequence,
            text_bytes: 0,
            rows: R::default(),
        };
        page.extend(std::iter::once(first).chain(messages));
        Some(page)
    }

    fn extend(&mut self, messages: impl IntoIterator<Item = MessageEntry>) {
        let Self {
            last,
            text_bytes,
            rows,
            ..
        } = self;
        rows.extend(messages.into_iter().inspect(|message| {
            *last = message.sequence;
            *text_bytes += message_bytes(message);
        }));
    }
}

fn message_bytes(message: &MessageEntry) -> usize {
    message.author.len()
        + message
            .presentation
            .author_identity
            .as_ref()
            .map_or(0, |author| {
                author.id.as_ref().len()
                    + author.model.as_ref().map_or(0, |model| {
                        model.id.len()
                            + model.provider.as_ref().map_or(0, String::len)
                            + model.label.as_ref().map_or(0, String::len)
                    })
            })
        + message
            .presentation
            .recipients
            .iter()
            .map(|recipient| {
                recipient.id.as_ref().len()
                    + recipient.name_at_commit.as_ref().map_or(0, String::len)
            })
            .sum::<usize>()
        + message
            .mention_spans
            .iter()
            .map(|span| span.participant.id.as_ref().len() + span.participant.display_name.len())
            .sum::<usize>()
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

/// What live delivery changed for the front end.
#[derive(Debug, PartialEq, Eq)]
pub enum LiveChange {
    /// Nothing, or rows appended to the last page.
    None,
    /// A new last page.
    Page,
    /// The set of pages.
    Replace,
}

/// How the watch delivered posts.
pub enum LiveBatch {
    /// Posts after the last delivery.
    Delta {
        /// Whether more follow.
        more: bool,
    },
    /// The latest page.
    Snapshot {
        /// Cursor for posts before it.
        older: Option<u64>,
    },
}

impl<R: PostRows> History<R> {
    /// Last shown sequence, or zero.
    pub fn last(&self) -> u64 {
        self.pages.back().map_or(0, |page| page.last)
    }

    fn observe_live(&mut self, messages: &[MessageEntry]) {
        if let Some(message) = messages.last() {
            self.live_tail = self.live_tail.max(message.sequence);
        }
    }

    /// Take posts from the watch. `follows` is whether the reader is at the latest post.
    pub fn apply_live(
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
            && tail.rows.count() + newer.len() <= LIVE_PAGE_ROWS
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
            self.append(Page::new(messages.into_iter().skip(start)));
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

    /// The read that extends the window backwards (`-1`) or jumps to the latest posts (`1`).
    pub fn bound(&self, direction: i32) -> Option<HistoryBound> {
        match direction {
            -1 => self.older.map(HistoryBound::Before),
            1 if self.newer => Some(HistoryBound::Latest),
            _ => None,
        }
    }

    /// Whether a read for `bound` still applies.
    pub fn has_bound(&self, bound: HistoryBound) -> bool {
        match bound {
            HistoryBound::Before(sequence) => self.older == Some(sequence),
            HistoryBound::Latest => self.newer,
            HistoryBound::After(_) => false,
        }
    }

    /// Add the page before the window. Returns whether posts were inserted above the reader.
    pub fn prepend(&mut self, messages: Vec<MessageEntry>, older: Option<u64>) -> bool {
        self.older = older;
        let Some(page) = Page::new(messages) else {
            return false;
        };
        if self.pages.len() == HISTORY_PAGES {
            self.pages.pop_back();
            self.newer = true;
        }
        self.pages.push_front(page);
        true
    }

    /// Take the latest page, replacing the window when it does not connect.
    pub fn latest(&mut self, messages: Vec<MessageEntry>, older: Option<u64>) {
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
            self.append(Page::new(
                messages
                    .into_iter()
                    .skip_while(|message| message.sequence <= last),
            ));
        } else {
            self.pages.clear();
            self.older = older;
            self.pages.extend(Page::new(messages));
        }
        self.newer = self.last() < self.live_tail;
    }

    /// Replace the window with the page around a chosen post.
    pub fn jump(&mut self, messages: Vec<MessageEntry>, older: Option<u64>, next_after: bool) {
        self.loaded = true;
        self.pages.clear();
        self.older = older;
        self.observe_live(&messages);
        self.pages.extend(Page::new(messages));
        self.newer = next_after || self.last() < self.live_tail;
    }

    /// Take a [`HistoryBound::Latest`] read sampled when `requested_tail` was the last post.
    pub fn complete_latest(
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

    fn append(&mut self, page: Option<Page<R>>) {
        if let Some(page) = page {
            if self.pages.len() == HISTORY_PAGES {
                self.pages.pop_front();
                self.older = self.pages.front().map(|page| page.first).filter(|n| *n > 1);
            }
            self.pages.push_back(page);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};

    #[test]
    fn shared_channels_precede_other_channels_and_direct_messages() {
        let entry = |id: &str, name: &str, direct| ChannelEntry {
            workspace_id: "workspace".into(),
            id: bkpr_protocol::channels::ChannelId(id.into()),
            name: name.into(),
            direct,
            can_post: true,
        };
        let mut channels = [
            entry("1", "#events", true),
            entry("2", "#other", false),
            entry("3", "#events", false),
            entry("4", "#team", false),
            entry("5", "#desk", false),
        ];
        channels.sort_by(|a, b| channel_order(a).cmp(&channel_order(b)));
        assert_eq!(
            channels.each_ref().map(|channel| channel.id.as_ref()),
            ["5", "4", "3", "1", "2"]
        );
    }

    #[derive(Clone, Default)]
    struct Shared(Rc<RefCell<Vec<u64>>>);

    impl PostRows for Shared {
        fn extend(&mut self, messages: impl Iterator<Item = MessageEntry>) {
            self.0
                .borrow_mut()
                .extend(messages.map(|message| message.sequence));
        }

        fn count(&self) -> usize {
            self.0.borrow().len()
        }
    }

    fn messages(sequences: std::ops::RangeInclusive<u64>) -> Vec<MessageEntry> {
        sequences
            .map(|sequence| MessageEntry {
                author: "Agent".into(),
                text: sequence.to_string(),
                sequence,
                presentation: Default::default(),
                attachments: Vec::new(),
                attachment_spans: Vec::new(),
                mention_spans: Vec::new(),
            })
            .collect()
    }

    fn bodies(history: &History<Shared>) -> Vec<u64> {
        history
            .pages
            .iter()
            .flat_map(|page| page.rows.0.borrow().clone())
            .collect()
    }

    #[test]
    fn older_prepend_preserves_recent_posts_and_refresh_deduplicates() {
        let mut history = History::<Shared>::default();
        history.latest(messages(5..=7), Some(5));
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(5)));
        assert!(history.prepend(messages(2..=4), Some(2)));
        assert_eq!(bodies(&history), vec![2, 3, 4, 5, 6, 7]);
        assert_eq!(history.bound(1), None);

        history.latest(messages(6..=8), Some(6));
        assert_eq!(bodies(&history), vec![2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(2)));

        assert!(!history.prepend(Vec::new(), None));
        assert_eq!(history.bound(-1), None);
        assert_eq!(bodies(&history), vec![2, 3, 4, 5, 6, 7, 8]);

        history.latest(messages(16..=17), Some(16));
        assert_eq!(bodies(&history), vec![16, 17]);
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(16)));
    }

    #[test]
    fn bounded_history_can_move_in_both_directions() {
        let mut history = History::<Shared>::default();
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
            vec![11, 12, 13, 14, 15, 16, 17, 18, 19, 20],
        );
    }

    #[test]
    fn live_posts_extend_published_rows_without_replacing_the_history_window() {
        let mut history = History::<Shared>::default();
        history.latest(messages(5..=7), Some(5));
        history.prepend(messages(2..=4), Some(2));
        let latest = history.pages.back().unwrap().rows.clone();
        assert_eq!(
            history.apply_live(messages(7..=8), LiveBatch::Delta { more: true }, false),
            LiveChange::None,
        );
        assert_eq!(history.bound(1), Some(HistoryBound::Latest));
        assert_eq!(
            history.apply_live(messages(9..=9), LiveBatch::Delta { more: false }, false),
            LiveChange::None,
        );
        assert_eq!(latest.0.borrow().clone(), vec![5, 6, 7, 8, 9],);
        assert_eq!(bodies(&history), vec![2, 3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(2)));
        assert_eq!(history.bound(1), None);
    }

    #[test]
    fn overflow_preserves_the_reading_window_until_newer_is_requested() {
        let mut history = History::<Shared>::default();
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
        let mut history = History::<Shared>::default();
        history.latest(messages(1..=3), None);
        assert_eq!(
            history.apply_live(
                messages(8..=9),
                LiveBatch::Snapshot { older: Some(8) },
                false
            ),
            LiveChange::None,
        );
        assert_eq!(bodies(&history), vec![1, 2, 3]);
        assert_eq!(history.bound(1), Some(HistoryBound::Latest));
        assert_eq!(
            history.apply_live(
                messages(8..=10),
                LiveBatch::Snapshot { older: Some(8) },
                true
            ),
            LiveChange::Replace,
        );
        assert_eq!(bodies(&history), vec![8, 9, 10]);
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(8)));
        assert_eq!(history.bound(1), None);
    }

    #[test]
    fn reconnect_merges_an_overlapping_snapshot_without_replacing_cached_rows() {
        let mut history = History::<Shared>::default();
        history.latest(messages(6..=8), Some(6));
        history.prepend(messages(3..=5), Some(3));
        let cached_head = history.pages.front().unwrap().rows.clone();
        assert_eq!(
            history.apply_live(
                messages(7..=10),
                LiveBatch::Snapshot { older: Some(7) },
                false,
            ),
            LiveChange::None,
        );
        assert!(Rc::ptr_eq(
            &cached_head.0,
            &history.pages.front().unwrap().rows.0
        ));
        assert_eq!(bodies(&history), vec![3, 4, 5, 6, 7, 8, 9, 10]);
        assert_eq!(history.bound(-1), Some(HistoryBound::Before(3)));
        assert_eq!(history.bound(1), None);
    }

    #[test]
    fn a_page_requested_before_live_delivery_does_not_duplicate_rows() {
        let mut history = History::<Shared>::default();
        history.latest(messages(1..=3), None);
        history.apply_live(messages(4..=5), LiveBatch::Delta { more: false }, true);
        history.complete_latest(messages(4..=6), Some(4), 3);
        assert_eq!(bodies(&history), vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn a_latest_receipt_cannot_replace_a_newer_live_suffix() {
        let mut history = History::<Shared>::default();
        history.latest(messages(1..=3), None);
        history.apply_live(messages(4..=6), LiveBatch::Delta { more: false }, true);
        let cached = history.pages.front().unwrap().rows.clone();

        history.complete_latest(messages(2..=5), Some(2), 3);

        assert!(Rc::ptr_eq(
            &cached.0,
            &history.pages.front().unwrap().rows.0
        ));
        assert_eq!(bodies(&history), vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(history.bound(1), None);
    }
}
