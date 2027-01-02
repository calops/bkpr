use super::super::roles_ui;
use super::questions::{self, Focus as QuestionFocus};
use super::upload::UploadProgress;
use super::{Active, Anchor, Chat, CopyAction, Draft, Picker, Roster, Send, chat_images};
use crate::app::inline_widget;
use crate::metadata::ModelCaption;
use bkpr_protocol::{
    ColorSource, Cursor, CursorShape, Frame, Image, ImageKey, SelectionSpan, Size, Style,
    channels::*,
};
use bkpr_tui_framework::{
    Rect, Role, Theme, UiSurface,
    button::{Button, State as ButtonState},
    clear,
    dialog::Face as FormFace,
    dropdown::{Dropdown, Layout as DropdownLayout},
    form, graphics_frame, markdown, safe_text, text, text_width, tile, window,
};
use std::os::fd::BorrowedFd;
use std::{
    borrow::Cow,
    collections::{HashMap, VecDeque},
    fmt::Write as _,
    hash::{DefaultHasher, Hash, Hasher},
    sync::Arc,
};
use unicode_segmentation::UnicodeSegmentation as _;
use unicode_width::UnicodeWidthStr as _;

#[path = "chat_cards.rs"]
mod cards;
use cards::{CardKey, Cards, REFERENCE_ACTION};

const MAX_NICK: u16 = 24;
const LIST_MIN_WIDTH: u16 = 55;
const MAX_COMPLETIONS: usize = 5;
const MAX_COMPOSER_ROWS: u16 = 10;
const COMPOSER_PROMPT: &str = "\u{3009}";
const COMPOSER_REPLY_PROMPT: &str = "\u{21aa}";
const COMPOSER_FALLBACK_PROMPT: &str = ">";

#[derive(Clone, Copy, Default)]
struct InlineResolution {
    dimensions: Option<(u32, u32)>,
    probed: Option<u64>,
}

pub(in crate::app) struct Entry {
    pub(super) message: ChannelMessage,
    document: markdown::Document,
    width: u16,
    graphics: bool,
    cells: (u32, u32),
    geometry: Vec<Option<markdown::IllustrationImage>>,
    resolved: Vec<InlineResolution>,
    inline_observed: Option<(bool, (u64, bool))>,
    layout: markdown::Layout,
    files: Vec<tile::Content<'static>>,
    file_grid: Vec<Rect>,
    inline_files: Vec<Option<usize>>,
    references: Vec<Reference<String>>,
    answer_link: Option<AnswerLink>,
    question_metrics: Option<QuestionMetrics>,
    history_prefix: Option<usize>,
}

struct AnswerLink {
    label: String,
    failure: Option<String>,
}

impl AnswerLink {
    fn caption(&self) -> &str {
        self.failure.as_deref().unwrap_or(&self.label)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct QuestionLayoutKey {
    width: u16,
    revision: u64,
    draft: Option<u64>,
    writable: bool,
}

impl QuestionLayoutKey {
    fn new(
        width: u16,
        form: &QuestionForm,
        draft: Option<&questions::Draft>,
        writable: bool,
    ) -> Self {
        Self {
            width,
            revision: form.revision,
            draft: draft.map(questions::Draft::revision),
            writable,
        }
    }
}

#[derive(Clone, Copy)]
struct QuestionMetrics {
    key: QuestionLayoutKey,
    height: usize,
}

struct Reference<L> {
    label: L,
    kind: AttachmentKind,
    glyph: char,
}

struct ReferencePaint {
    rect: Rect,
    key: CardKey,
    entry: usize,
    presentation: Option<(ButtonState, bool)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DraftReferenceKey {
    id: uuid::Uuid,
    rect: Rect,
    slot: usize,
    kind: AttachmentKind,
}

struct DraftReferencePaint {
    key: DraftReferenceKey,
    glyph: Option<char>,
    graphical: bool,
}

impl DraftReferencePaint {
    fn new(key: DraftReferenceKey) -> Self {
        Self {
            key,
            glyph: None,
            graphical: false,
        }
    }

    fn paint(&mut self, frame: &mut Frame, theme: &Theme, draft: &Draft, caption: &str) {
        let glyph = if self.graphical {
            *self.glyph.get_or_insert_with(|| {
                let file = &draft.files[self.key.slot].file;
                cards::file_icon(file.name(), file.mime()).glyph
            })
        } else {
            ' '
        };
        Reference {
            label: &caption[1..caption.len() - 1],
            kind: self.key.kind,
            glyph,
        }
        .paint(
            frame,
            theme,
            self.key.rect,
            ButtonState::Idle,
            self.graphical,
        );
    }
}

fn reference_face(kind: AttachmentKind) -> crate::chrome_graphics::FormControlFace {
    use crate::chrome_graphics::FormControlFace;
    match kind {
        AttachmentKind::Image => FormControlFace::Action,
        AttachmentKind::File => FormControlFace::Neutral,
    }
}

impl<L: AsRef<str>> Reference<L> {
    fn paint(
        &self,
        frame: &mut Frame,
        theme: &Theme,
        rect: Rect,
        state: ButtonState,
        graphical: bool,
    ) {
        let mut utf8 = [0; 4];
        let glyph = self.glyph.encode_utf8(&mut utf8);
        let button = Button::graphical_icon_caption(glyph, self.label.as_ref());
        match self.kind {
            AttachmentKind::Image => {
                button.paint(frame, rect, theme.style(Role::Accent), state, graphical)
            }
            AttachmentKind::File => {
                button.paint_with_ink(frame, rect, theme.style(Role::Info), state, graphical)
            }
        }
    }
}

impl Entry {
    pub(super) fn new(copy: CopyAction, message: ChannelMessage) -> Self {
        let body = message
            .question_form
            .as_ref()
            .and_then(|form| message.text.get(..form.fallback_start as usize))
            .unwrap_or(&message.text);
        let spans = message
            .attachment_spans
            .iter()
            .map(|span| span.start as usize..span.end as usize)
            .collect::<Vec<_>>();
        let document = markdown::Document::parse_highlighted_with_atoms(body, &spans);
        let answer_link = message.question_answer.as_ref().map(|answer| {
            let name = safe_text(&answer.asker.display_name);
            let name = name.trim();
            let name = if name.is_empty() { "the agent" } else { name };
            AnswerLink {
                label: format!("You answered {name}"),
                failure: None,
            }
        });
        let (files, references) = message
            .attachments
            .iter()
            .enumerate()
            .map(|(slot, attachment)| {
                let (file, glyph) = cards::file_label(copy, attachment);
                let reference = attachment.reference(slot);
                (
                    file,
                    Reference {
                        label: reference.to_string(),
                        kind: reference.kind,
                        glyph,
                    },
                )
            })
            .unzip();
        let inline_files: Vec<_> = document
            .images()
            .iter()
            .map(|image| {
                let id = image.destination.strip_prefix("attachment:")?;
                message.attachments.iter().position(|file| {
                    file.id.as_ref() == id
                        && (file.may_have_thumbnail() || inline_widget::is_widget(file))
                })
            })
            .collect();
        let geometry = inline_files
            .iter()
            .map(|slot| slot.map(|_| markdown::IllustrationImage::Pending))
            .collect();
        let resolved = vec![InlineResolution::default(); message.attachments.len()];
        Self {
            message,
            document,
            width: 0,
            graphics: false,
            cells: (0, 0),
            geometry,
            resolved,
            inline_observed: None,
            inline_files,
            files,
            file_grid: Vec::new(),
            references,
            layout: markdown::Layout::default(),
            answer_link,
            question_metrics: None,
            history_prefix: None,
        }
    }

    pub(super) fn show_answer_details(&mut self) {
        if let Some(link) = &mut self.answer_link
            && link.failure.is_none()
        {
            link.failure = Some(format!("Question unavailable · {}", link.label));
            self.width = 0;
        }
    }

    pub(super) fn replace_question(&mut self, form: QuestionForm) -> bool {
        let Some(current) = &mut self.message.question_form else {
            return false;
        };
        if form.revision < current.revision
            || form.fallback_start != current.fallback_start
            || form.questions != current.questions
        {
            return false;
        }
        if current.revision != form.revision
            || current.state != form.state
            || current.author_departed != form.author_departed
        {
            current.revision = form.revision;
            current.state = form.state;
            current.author_departed = form.author_departed;
            if let Some(metrics) = &mut self.question_metrics {
                // Keep the prior height to remap the held transcript anchor.
                metrics.key.width = 0;
            }
        }
        true
    }

    fn measure_question(
        &mut self,
        width: u16,
        draft: Option<&questions::Draft>,
        writable: bool,
        reveal: Option<QuestionReveal>,
    ) -> Option<(Option<questions::Control>, usize)> {
        let form = self.message.question_form.as_ref()?;
        let key = QuestionLayoutKey::new(width, form, draft, writable);
        let metrics = &mut self.question_metrics;
        if reveal.is_none() && metrics.is_some_and(|metrics| metrics.key == key) {
            return None;
        }
        questions::with_layout(form, draft, width, writable, |layout| {
            *metrics = Some(QuestionMetrics {
                key,
                height: layout.height(),
            });
            match reveal?.control.or_else(|| layout.step(None, false)) {
                Some(control) => Some((Some(control), layout.focus_row(control)?)),
                None => Some((None, layout.anchor_row()?)),
            }
        })
    }

    fn question_rows(&self) -> usize {
        self.question_metrics.map_or(0, |metrics| metrics.height)
    }

    fn shows_reply(&self) -> bool {
        self.answer_link.is_none() && self.message.message.reply_to.is_some()
    }

    fn history_prefix(&self, compact: bool) -> usize {
        usize::from(self.has_header(compact))
            + self.meta_rows()
            + usize::from(self.answer_link.is_some())
    }

    pub(super) fn sequence(&self) -> u64 {
        self.message.message.sequence
    }

    fn wrap(
        &mut self,
        (width, graphics, cells): (u16, bool, (u32, u32)),
        // Whether a widget has room changes with the history's height, not with `images`.
        revision @ (images, _): (u64, bool),
        mut dimensions: impl FnMut(&AttachmentId) -> Option<(u32, u32)>,
        widget_rows: impl Fn(usize) -> u16,
    ) {
        let size_changed = self.width != width || self.graphics != graphics || self.cells != cells;
        let revision_changed = self.inline_observed != Some((graphics, revision));
        if !size_changed && !revision_changed {
            return;
        }
        let mut geometry_changed = false;
        if revision_changed {
            for index in 0..self.inline_files.len() {
                let next = if let Some(slot) = self.inline_files[index] {
                    let previous = self.geometry[index];
                    if inline_widget::is_widget(&self.message.attachments[slot]) {
                        // One line for its name and buttons.
                        let rows = 1 + if graphics { widget_rows(index) } else { 0 };
                        Some(markdown::IllustrationImage::Block { rows })
                    } else if matches!(previous, Some(markdown::IllustrationImage::Sized { .. })) {
                        previous
                    } else if !graphics {
                        Some(markdown::IllustrationImage::Pending)
                    } else {
                        let resolution = &mut self.resolved[slot];
                        if resolution.dimensions.is_none() && resolution.probed != Some(images) {
                            resolution.dimensions = dimensions(&self.message.attachments[slot].id);
                            resolution.probed = Some(images);
                        }
                        Some(
                            resolution
                                .dimensions
                                .map(|(width, height)| markdown::IllustrationImage::Sized {
                                    width,
                                    height,
                                })
                                .unwrap_or(markdown::IllustrationImage::Pending),
                        )
                    }
                } else {
                    None
                };
                if self.geometry[index] != next {
                    self.geometry[index] = next;
                    geometry_changed = true;
                }
            }
            self.inline_observed = Some((graphics, revision));
        }
        if !size_changed && !geometry_changed {
            return;
        }
        self.width = width;
        self.graphics = graphics;
        self.cells = cells;
        if self
            .answer_link
            .as_ref()
            .is_none_or(|link| link.failure.is_some())
        {
            let geometry = &self.geometry;
            self.document.layout_illustrations(
                width.into(),
                cells,
                graphics,
                &mut self.layout,
                |index| geometry.get(index).copied().flatten(),
            );
        }
        tile::pack(
            &mut self.file_grid,
            width,
            self.files.iter().map(tile::Content::widths),
        );
    }

    fn meta_rows(&self) -> usize {
        let meta = &self.message.message;
        usize::from(meta.intent != PostIntent::Note)
            + usize::from(self.shows_reply())
            + usize::from(!meta.mentions.is_empty())
            + usize::from(meta.role.is_some())
    }

    fn text_rows(&self) -> usize {
        self.layout.len().max(usize::from(
            self.files.is_empty()
                && self.answer_link.is_none()
                && self.message.question_form.is_none(),
        ))
    }

    fn has_header(&self, compact: bool) -> bool {
        compact || self.message.author_model.is_some()
    }

    fn file_rows(&self) -> usize {
        self.file_grid
            .last()
            .map_or(0, |item| usize::from(item.y + item.height))
    }
}

fn mention_runs(
    run: markdown::Run<'_>,
    spans: &[ChannelResolvedMentionSpan],
    mut push: impl FnMut(&str, Option<Role>),
) {
    let Some(source) = run.source.filter(|_| {
        !run.style.inline_code && !run.style.fenced_code && !run.style.quote && !run.style.link
    }) else {
        push(run.text, None);
        return;
    };
    let first = spans.partition_point(|span| span.end as usize <= source.start);
    let spans = &spans[first..];
    if spans
        .first()
        .is_none_or(|span| span.start as usize >= source.end)
    {
        push(run.text, None);
        return;
    }

    let mut range_start = 0;
    let mut active_role = None;
    let span_role = |span: &ChannelResolvedMentionSpan| {
        (span.participant.kind == ParticipantKind::Agent).then(|| sender_role(&span.participant))
    };
    let mut spans = spans.iter();
    let mut span = spans.next();
    let mut ink = span.and_then(span_role);
    for (at, glyph) in run.text.grapheme_indices(true) {
        let start = source.start + at;
        let end = start + glyph.len();
        while span.is_some_and(|span| span.end as usize <= start) {
            span = spans.next();
            ink = span.and_then(span_role);
        }
        let role = ink.filter(|_| {
            span.is_some_and(|span| span.start as usize <= start && end <= span.end as usize)
        });
        if role != active_role {
            if at > range_start {
                push(&run.text[range_start..at], active_role);
            }
            range_start = at;
            active_role = role;
        }
    }
    push(&run.text[range_start..], active_role);
}

fn row_glyphs<'a, 'layout>(
    row: markdown::RowView<'a, 'layout>,
    x: u16,
) -> impl Iterator<Item = (u16, u16, &'a str)> + use<'a, 'layout> {
    row.runs()
        .flat_map(|run| run.text.graphemes(true))
        .scan(x, |col, glyph| {
            let start = *col;
            *col += glyph.width() as u16;
            Some((start, *col, glyph))
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Hit {
    Channel(usize),
    List,
    OpenChannels,
    History(Option<usize>),
    File(CardKey),
    FileAction(CardKey, usize),
    FileReference(CardKey),
    Widget(inline_widget::Key),
    /// Run or stop one widget; `index` only picks its button's paint slot.
    WidgetControl {
        key: inline_widget::Key,
        index: usize,
        running: bool,
    },
    /// Fill the screen with one widget; `index` as above.
    WidgetMaximize {
        key: inline_widget::Key,
        index: usize,
    },
    Composer,
    Attach,
    Send,
    RemoveFile(usize),
    CancelUpload,
    RetryPost,
    Mention(usize),
    Latest,
    OldestQuestion,
    QuestionForm(u64),
    QuestionAnswer(u64),
    Create,
    Manage,
    Members,
    MemberBack,
    MemberRail,
    Divider(bkpr_protocol::Axis),
    Invite,
    Assign,
    PickerBody,
    PickerOption(usize),
}

impl Paint {
    pub(super) fn has_member_rail(&self) -> bool {
        self.hits.iter().any(|(_, hit)| *hit == Hit::MemberRail)
    }
}

const BUTTON_SLOTS: usize = 6 + MAX_ATTACHMENTS + 2 * inline_widget::CONTROLS;
const REMOVE_FILE: &str = "Remove";

const MEMBER_BACK: &str = "Back";
pub(super) fn assignment_label(entry: &ChannelRosterEntry) -> String {
    let binding = entry.binding.as_ref().expect("eligible assignment choice");
    let suffix: String = binding.launch_id.chars().take(8).collect();
    format!(
        "{} · {}",
        safe_text(&suffix),
        safe_text(&entry.participant.display_name)
    )
}

impl Hit {
    fn button(self) -> Option<(usize, &'static str)> {
        match self {
            Self::Create => Some((0, "\u{f0415} New channel")),
            Self::Manage => Some((1, "\u{f0493} Settings")),
            Self::Members => Some((2, "Members")),
            Self::MemberBack => Some((3, MEMBER_BACK)),
            Self::Attach => Some((4, "\u{f0c6} Attach")),
            Self::Send => Some((5, "\u{f1d8} Send")),
            Self::CancelUpload => Some((4, "Cancel upload")),
            Self::RetryPost => Some((4, "Retry post")),
            Self::RemoveFile(index) => Some((6 + index, REMOVE_FILE)),
            Self::WidgetControl { index, running, .. } => Some((
                6 + MAX_ATTACHMENTS + index,
                if running { "Stop" } else { "Run" },
            )),
            Self::WidgetMaximize { index, .. } => Some((
                6 + MAX_ATTACHMENTS + inline_widget::CONTROLS + index,
                "Maximize",
            )),
            _ => None,
        }
    }
}

fn button_hit(hit: Hit) -> bool {
    hit.button().is_some()
        || matches!(
            hit,
            Hit::Invite
                | Hit::Assign
                | Hit::PickerBody
                | Hit::PickerOption(_)
                | Hit::FileReference(_)
                | Hit::Widget(_)
                | Hit::OldestQuestion
                | Hit::QuestionAnswer(_)
        )
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum MemberGroup {
    Coordinator,
    Agents,
    Users,
}

pub(super) fn member_group(entry: &ChannelRosterEntry) -> MemberGroup {
    if let Some(attribution) = &entry.role {
        return match attribution.role {
            bkpr_protocol::roles::WorkspaceRole::Coordinator => MemberGroup::Coordinator,
        };
    }
    match entry.participant.kind {
        // The backend is never a member; an unexpected row must not look like the user.
        ParticipantKind::Agent | ParticipantKind::System => MemberGroup::Agents,
        ParticipantKind::User => MemberGroup::Users,
    }
}

impl MemberGroup {
    const ALL: [Self; 3] = [Self::Coordinator, Self::Agents, Self::Users];

    fn label(self) -> &'static str {
        match self {
            Self::Coordinator => roles_ui::label(bkpr_protocol::roles::WorkspaceRole::Coordinator),
            Self::Agents => "Agents",
            Self::Users => "Users",
        }
    }
}

struct Range {
    sequence: u64,
    start: usize,
    len: usize,
    question: Option<(usize, usize)>,
}

#[derive(Clone, Copy)]
struct QuestionPaint {
    sequence: u64,
    entry: usize,
    view: form::Viewport,
    key: QuestionLayoutKey,
}

impl QuestionPaint {
    fn geometry(self) -> (Rect, usize, QuestionLayoutKey) {
        (self.view.area, self.view.first_row, self.key)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct HistoryRow {
    sequence: u64,
    offset: usize,
    y: u16,
    x: u16,
    prefix: u16,
    end: u16,
}

impl HistoryRow {
    fn text(self, entries: &VecDeque<Entry>) -> Option<markdown::RowView<'_, '_>> {
        let index = entries
            .binary_search_by_key(&self.sequence, Entry::sequence)
            .ok()?;
        let entry = &entries[index];
        entry.document.row(&entry.layout, self.offset)
    }
}

#[derive(Clone, Copy)]
enum LayoutAnchor {
    Illustration { image: usize, offset: usize },
    Prose(usize),
}

fn illustration_coverage(layout: &markdown::Layout, end: usize) -> usize {
    let mut covered = 0usize;
    let mut cursor = 0usize;
    for block in layout.illustrations() {
        if block.rows.start >= end {
            break;
        }
        let start = block.rows.start.max(cursor);
        let stop = block.rows.end.min(end);
        if stop > start {
            covered += stop - start;
            cursor = stop;
        }
    }
    covered
}

fn layout_anchor_target(layout: &markdown::Layout, row: usize) -> LayoutAnchor {
    if let Some(block) = layout
        .illustrations()
        .iter()
        .find(|block| block.rows.contains(&row))
    {
        return LayoutAnchor::Illustration {
            image: block.image,
            offset: row.saturating_sub(block.rows.start),
        };
    }
    let prose = row
        .saturating_add(1)
        .saturating_sub(illustration_coverage(layout, row.saturating_add(1)));
    LayoutAnchor::Prose(prose)
}

fn resolve_layout_anchor(
    layout: &markdown::Layout,
    target: LayoutAnchor,
    fallback: usize,
) -> usize {
    let len = layout.len();
    if len == 0 {
        return 0;
    }
    let resolved = match target {
        LayoutAnchor::Illustration { image, offset } => layout
            .illustrations()
            .iter()
            .find(|block| block.image == image)
            .map(|block| {
                let rows = block.rows.len();
                block.rows.start + if rows == 0 { 0 } else { offset.min(rows - 1) }
            }),
        LayoutAnchor::Prose(ordinal) => {
            let mut cursor = 0usize;
            let mut seen = 0usize;
            let mut found = None;
            for block in layout.illustrations() {
                let start = block.rows.start.min(len).max(cursor);
                let gap = start.saturating_sub(cursor);
                if ordinal > seen && ordinal <= seen.saturating_add(gap) {
                    found = Some(cursor + (ordinal - seen - 1).min(gap - 1));
                    break;
                }
                seen += gap;
                cursor = cursor.max(block.rows.end.min(len));
            }
            if found.is_none() {
                let gap = len.saturating_sub(cursor);
                if ordinal > seen && ordinal <= seen.saturating_add(gap) {
                    found = Some(cursor + (ordinal - seen - 1).min(gap - 1));
                }
            }
            found
        }
    };
    resolved.unwrap_or_else(|| fallback.min(len - 1))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Point {
    row: usize,
    start: u16,
    end: u16,
}

struct HistorySelection {
    anchor: Point,
    head: Point,
    dragging: bool,
}

impl HistorySelection {
    fn bounds(&self) -> (Point, Point) {
        (self.anchor.min(self.head), self.anchor.max(self.head))
    }
}

struct ImageShard {
    key: Option<ImageKey>,
    id: String,
    frame: Frame,
    used: bool,
}

struct ImageShards {
    size: Size,
    shards: Vec<ImageShard>,
}

impl ImageShards {
    fn new(size: Size) -> Self {
        Self {
            size,
            shards: Vec::new(),
        }
    }

    fn begin_frame(&mut self, size: Size) {
        self.size = size;
        for shard in &mut self.shards {
            shard.used = false;
            shard.frame.size = size;
            shard.frame.images.clear();
            shard.frame.placements.clear();
        }
    }

    fn reset(&mut self) {
        for shard in &mut self.shards {
            shard.used = false;
            shard.frame.images.clear();
            shard.frame.placements.clear();
        }
    }

    fn frame_for(&mut self, image: &Arc<Image>) -> &mut Frame {
        let key = image.key();
        let index = if let Some(index) = self.shards.iter().position(|shard| shard.key == Some(key))
        {
            index
        } else if let Some(index) = self.shards.iter().position(|shard| !shard.used) {
            index
        } else {
            self.shards.push(ImageShard {
                key: None,
                id: String::new(),
                frame: graphics_frame(self.size),
                used: false,
            });
            self.shards.len() - 1
        };
        let shard = &mut self.shards[index];
        if shard.key != Some(key) {
            shard.key = Some(key);
            shard.id.clear();
            write!(shard.id, "ui:chat-images:{}:{}", key.id, key.generation)
                .expect("write image shard id");
        }
        shard.used = true;
        debug_assert!(image.pixels.len() <= bkpr_tui_framework::MAX_IMAGE_FRAME_BYTES);
        &mut shard.frame
    }

    fn surfaces(&self) -> impl Iterator<Item = (&str, &Frame)> {
        self.shards
            .iter()
            .filter(|shard| !shard.frame.placements.is_empty())
            .map(|shard| (shard.id.as_str(), &shard.frame))
    }

    fn hit_test(&self, x: f32, y: f32) -> Option<Arc<Image>> {
        self.shards
            .iter()
            .rev()
            .filter(|shard| !shard.frame.placements.is_empty())
            .find_map(|shard| bkpr_tui_framework::image_viewer::hit_test(&shard.frame, x, y))
    }
}

pub(super) struct Paint {
    pub(super) surface: UiSurface,
    pub(super) rendered: Vec<u64>,
    cards: Cards,
    references: Vec<ReferencePaint>,
    draft_references: Vec<DraftReferencePaint>,
    hits: Vec<(Rect, Hit)>,
    button_pointer: Option<(u16, u16)>,
    button_press: Option<(Rect, Hit)>,
    controls_key: Option<ControlsPaintKey>,
    painted_buttons: [Option<(ButtonState, bool)>; BUTTON_SLOTS],
    picker_menu: Option<DropdownLayout>,
    picker_popup: UiSurface,
    picker_face: Option<(ButtonState, bool)>,
    picker_feedback: Option<(window::PopupRim, Option<usize>)>,
    hovered_channel: Option<ChannelId>,
    row_highlights: [Option<Rect>; 2],
    inlays: Vec<(Rect, Rect, Option<u8>)>,
    inlay_mask: Option<u8>,
    outer: Rect,
    images: ImageShards,
    widget: inline_widget::InlineWidgets,
    history: Rect,
    completion_capacity: usize,
    mention_visible: bool,
    /// A visible post addresses someone the loaded history can't name.
    unnamed_mention: bool,
    member_page_rows: usize,
    members_max_scroll: usize,
    composer_width: u16,
    composer: Option<ComposerPaint>,
    composer_dirty: bool,
    composer_view: bool,
    composer_text: Option<ComposerText>,
    upload_progress: Option<UploadProgress>,
    upload_status: Option<Rect>,
    ranges: Vec<Range>,
    questions: Vec<QuestionPaint>,
    pending_question_reveal: Option<QuestionReveal>,
    initial_question_focus: Option<(u64, questions::Control)>,
    oldest: Option<(questions::Target, String)>,
    start: usize,
    tail: usize,
    key: Option<PaintKey>,
    rows: Vec<HistoryRow>,
    previous_rows: Vec<HistoryRow>,
    selection: Option<HistorySelection>,
    selection_spans: Vec<SelectionSpan>,
    copy_selection: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PaintKey {
    outer: Rect,
    size: Size,
    theme: u64,
    read_only: bool,
    graphics: bool,
    focused: bool,
    backgrounds: [ColorSource; 3],
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ControlsPaintKey {
    pointer: Option<(u16, u16)>,
    press: Option<(Rect, Hit)>,
    picker: Option<Picker>,
    sources: [Option<ImageKey>; 10],
}

#[derive(Clone, Copy)]
struct ComposerPaint {
    area: Rect,
    input: Rect,
    rows: u16,
    max_rows: u16,
    min_rows: u16,
    min_wrap: u16,
    prompt: &'static str,
    scrollbar: bool,
    side_wrap: Option<u16>,
    layout_width: u16,
    primary_prompt: &'static str,
    items: [Option<(Hit, u16)>; 2],
    controls: [Option<ComposerControl>; 2],
    fallback_layout: bool,
    focused: bool,
    stable_thread: bool,
}

impl UploadProgress {
    fn label(self) -> Cow<'static, str> {
        match self {
            Self::Transferring { done, total } => {
                Cow::Owned(format!("Uploading files · {done}/{total} B"))
            }
            Self::Canceling => Cow::Borrowed("Canceling upload…"),
            Self::Posting => Cow::Borrowed("Sending…"),
        }
    }
}

struct ComposerText {
    lines: Vec<std::ops::Range<usize>>,
    caret: usize,
}

impl ComposerText {
    fn new(draft: Option<&Draft>, columns: u16) -> Self {
        let (lines, caret) = draft.map_or_else(
            || (Vec::new(), 0),
            |draft| draft.lines(usize::from(columns)),
        );
        Self { lines, caret }
    }

    fn rows(&self, max: u16) -> u16 {
        self.lines.len().max(1).min(usize::from(max)) as u16
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ComposerControl {
    hit: Hit,
    x: u16,
    row: u16,
    width: u16,
}

struct ComposerMetrics {
    prompt: &'static str,
    input_width: u16,
    wrap_width: u16,
    scrollbar: bool,
    rows: u16,
    min_rows: u16,
    min_wrap: u16,
    controls: [Option<ComposerControl>; 2],
    text: ComposerText,
    side_wrap: Option<u16>,
}

fn prompt_columns(prompt: &str) -> u16 {
    text_width(prompt) as u16 + u16::from(!prompt.is_empty())
}

fn composer_input_width(
    width: u16,
    max_rows: u16,
    prompt: &'static str,
    items: [Option<(Hit, u16)>; 2],
    stacked: bool,
) -> Option<(u16, u16, u16)> {
    if width == 0 || max_rows == 0 {
        return None;
    }
    let count = items.iter().flatten().count();
    if stacked && (count != 2 || max_rows < 2) {
        return None;
    }
    let block = match count {
        2 if stacked => items.iter().flatten().map(|(_, width)| *width).max()?,
        2 => {
            let (_, first) = items[0]?;
            let (_, second) = items[1]?;
            first.checked_add(1)?.checked_add(second)?
        }
        1 => items.iter().flatten().next()?.1,
        _ => 0,
    };
    let reserve = if block == 0 { 0 } else { block + 2 };
    let input_width = width.checked_sub(reserve)?;
    let base_wrap = input_width.checked_sub(prompt_columns(prompt) + 1)?;
    let minimum = if block > 0 { 2 } else { 1 };
    (base_wrap >= minimum).then_some((block, input_width, base_wrap))
}

fn attempt_composer_layout(
    width: u16,
    max_rows: u16,
    draft: Option<&Draft>,
    prompt: &'static str,
    items: [Option<(Hit, u16)>; 2],
    stacked: bool,
) -> Option<ComposerMetrics> {
    let (block, input_width, base_wrap) =
        composer_input_width(width, max_rows, prompt, items, stacked)?;
    let count = items.iter().flatten().count();
    let min_rows = if stacked { 2 } else { 1 };
    let min_wrap = if block > 0 { 2 } else { 1 };
    let required_wrap = min_wrap.max(draft.map_or(1, Draft::minimum_wrap));
    let scrollbar = if draft.is_some_and(|draft| !draft.fits_rows(base_wrap, max_rows)) {
        let narrowed = base_wrap.saturating_sub(1);
        if narrowed < min_wrap {
            return None;
        }
        narrowed >= required_wrap || base_wrap < required_wrap
    } else {
        false
    };
    let wrap_width = if scrollbar {
        base_wrap.saturating_sub(1)
    } else {
        base_wrap
    };
    if wrap_width < required_wrap {
        return None;
    }
    let text = ComposerText::new(draft, wrap_width);
    let rows = text.rows(max_rows).max(min_rows);
    let mut controls = [None; 2];
    let right = width - 1;
    if count == 2 {
        let x = right - block;
        if stacked {
            for (slot, item) in items.iter().enumerate() {
                if let Some((hit, _)) = item {
                    controls[slot] = Some(ComposerControl {
                        hit: *hit,
                        x,
                        row: slot as u16,
                        width: block,
                    });
                }
            }
        } else {
            let (first_hit, first_width) = items[0]?;
            controls[0] = Some(ComposerControl {
                hit: first_hit,
                x,
                row: 0,
                width: first_width,
            });
            if let Some((hit, width)) = items[1] {
                controls[1] = Some(ComposerControl {
                    hit,
                    x: x + first_width + 1,
                    row: 0,
                    width,
                });
            }
        }
    } else if count == 1 {
        let (slot, (hit, button_width)) = items
            .iter()
            .enumerate()
            .find_map(|(index, item)| item.map(|value| (index, value)))?;
        controls[slot] = Some(ComposerControl {
            hit,
            x: right - button_width,
            row: 0,
            width: button_width,
        });
    }
    Some(ComposerMetrics {
        prompt,
        input_width,
        wrap_width,
        scrollbar,
        rows,
        min_rows,
        min_wrap,
        controls,
        text,
        side_wrap: None,
    })
}

fn draft_affects_thread(draft: Option<&Draft>) -> bool {
    draft.is_some_and(|draft| {
        draft.completion.is_some() || draft.error.is_some() || draft.input.error().is_some()
    })
}

impl Default for Paint {
    fn default() -> Self {
        let initial = Size {
            cols: 1,
            rows: 1,
            cell_width: 1,
            cell_height: 1,
        };
        Self {
            surface: UiSurface::new(initial),
            rendered: Vec::new(),
            cards: Cards::default(),
            references: Vec::new(),
            draft_references: Vec::new(),
            hits: Vec::new(),
            button_pointer: None,
            button_press: None,
            controls_key: None,
            painted_buttons: [None; BUTTON_SLOTS],
            picker_menu: None,
            picker_popup: UiSurface::new(initial),
            picker_face: None,
            picker_feedback: None,
            hovered_channel: None,
            row_highlights: [None; 2],
            inlays: Vec::with_capacity(2),
            inlay_mask: None,
            outer: Rect::default(),
            images: ImageShards::new(initial),
            widget: inline_widget::InlineWidgets::default(),
            history: Rect::default(),
            completion_capacity: 0,
            mention_visible: false,
            unnamed_mention: false,
            member_page_rows: 0,
            members_max_scroll: 0,
            composer_width: 1,
            composer: None,
            composer_dirty: false,
            composer_view: false,
            composer_text: None,
            upload_progress: None,
            upload_status: None,
            ranges: Vec::new(),
            questions: Vec::new(),
            pending_question_reveal: None,
            initial_question_focus: None,
            oldest: None,
            start: 0,
            tail: 0,
            key: None,
            rows: Vec::new(),
            previous_rows: Vec::new(),
            selection: None,
            selection_spans: Vec::new(),
            copy_selection: false,
        }
    }
}

impl Paint {
    pub(super) fn with_widget(endpoint: &crate::transport::Endpoint) -> Self {
        Self {
            widget: inline_widget::InlineWidgets::new(endpoint),
            ..Self::default()
        }
    }

    /// The widget under an outer-local point, and the history cell there.
    fn widget_cell(&self, point: Option<(u16, u16)>) -> Option<inline_widget::Point> {
        let (x, y) = point?;
        let Some(Hit::Widget(key)) = self.hit(x, y) else {
            return None;
        };
        Some((key, (x - self.history.x, y - self.history.y)))
    }

    /// Draw a widget reference: a line with its buttons and name, then the widget itself
    /// once it runs.
    #[allow(clippy::too_many_arguments)]
    fn widget_slot(
        &mut self,
        theme: &Theme,
        key: inline_widget::Key,
        file: &AttachmentDescriptor,
        alt: &str,
        (x, origin, width): (u16, i32, u16),
        graphics: bool,
        background: ColorSource,
    ) {
        let area = self.history;
        let limit = area.height.saturating_sub(1);
        let running = self.widget.running(key);
        let note = self.widget.note(key, file, graphics, limit);
        let line = u16::try_from(origin).ok().filter(|&y| y < area.height);
        if let Some(mut bounds) = line.map(|y| row(x, area.y + y, width)) {
            let control = |(_, hit): &&(Rect, Hit)| matches!(hit, Hit::WidgetControl { .. });
            let index = self.hits.iter().filter(control).count();
            let mut hits = Vec::new();
            let assigned = self
                .hits
                .iter()
                .filter(|(_, hit)| matches!(hit, Hit::WidgetControl { running: true, .. }))
                .count();
            let reserved = self.widget.running_count().saturating_sub(assigned);
            if index < inline_widget::CONTROLS
                && (running || index + reserved < inline_widget::CONTROLS)
                && self.widget.controllable(key, file, graphics, limit)
            {
                hits.push(Hit::WidgetControl {
                    key,
                    index,
                    running,
                });
                if self.widget.enlargeable(key) {
                    hits.push(Hit::WidgetMaximize { key, index });
                }
            }
            for hit in hits {
                let (_, label) = hit.button().expect("widget button");
                let button = Rect {
                    width: Button::new(label).width().min(bounds.width),
                    ..bounds
                };
                if button.width == 0 {
                    break;
                }
                self.target(button, hit);
                bounds.x += button.width + 1;
                bounds.width = bounds.width.saturating_sub(button.width + 1);
            }
            // A problem comes first, so a long name can't hide it.
            let text = match note {
                Some(note) if note == inline_widget::IDLE => format!("{} · {note}", safe_text(alt)),
                Some(note) => format!("{note} · {}", safe_text(alt)),
                None => safe_text(alt),
            };
            self.card_line(theme, bounds, &text, Role::Muted, false, background);
        }
        let origin = (i32::from(x - area.x), origin + 1);
        let history = area.size(self.images.size);
        if graphics
            && let Some(shown) = self
                .widget
                .place(key, origin, (width, limit), area, history)
        {
            self.target(shown, Hit::Widget(key));
        }
    }

    fn button_at(&self, (x, y): (u16, u16)) -> Option<(Rect, Hit)> {
        self.hits.iter().rev().find_map(|&(rect, hit)| {
            ((button_hit(hit) || matches!(hit, Hit::FileAction(..))) && rect.contains(x, y))
                .then_some((rect, hit))
        })
    }

    pub(super) fn invalidate_hits(&mut self) {
        self.hits.clear();
        self.cards.clear();
        self.references.clear();
        self.draft_references.clear();
        self.controls_key = None;
        self.button_press = None;
        self.button_pointer = None;
        self.rendered.clear();
        self.ranges.clear();
        self.questions.clear();
        self.pending_question_reveal = None;
        self.initial_question_focus = None;
        self.oldest = None;
        self.rows.clear();
        self.completion_capacity = 0;
        self.member_page_rows = 0;
        self.mention_visible = false;
        self.unnamed_mention = false;
        self.composer = None;
        self.picker_menu = None;
        self.clear_selection();
        self.key = None;
    }

    pub(super) fn hit(&self, x: u16, y: u16) -> Option<Hit> {
        self.hits
            .iter()
            .rev()
            .find(|(rect, _)| rect.contains(x, y))
            .map(|(_, hit)| *hit)
    }

    pub(super) fn has_hit(&self, target: Hit) -> bool {
        self.hits.iter().any(|(_, hit)| *hit == target)
    }

    pub(super) fn mention_visible(&self) -> bool {
        self.mention_visible
    }

    pub(super) fn unnamed_mention(&self) -> bool {
        self.unnamed_mention
    }

    pub(super) fn picker_page(&self) -> isize {
        self.picker_menu
            .map_or(0, |menu| menu.bounds().height as isize)
    }

    pub(super) fn divider(&self, point: (u16, u16)) -> Option<(Rect, bkpr_protocol::Axis)> {
        let x = point.0.checked_sub(self.outer.x)?;
        let y = point.1.checked_sub(self.outer.y)?;
        if self
            .picker_menu
            .is_some_and(|menu| menu.outer().contains(x, y))
        {
            return None;
        }
        self.hits.iter().rev().find_map(|(rect, hit)| match hit {
            Hit::Divider(axis) if rect.contains(x, y) => Some((
                Rect {
                    x: rect.x + self.outer.x,
                    y: rect.y + self.outer.y,
                    ..*rect
                },
                *axis,
            )),
            _ => None,
        })
    }

    pub(super) fn page_rows(&self) -> u16 {
        self.history.height.saturating_sub(1)
    }

    fn question(&self, sequence: u64) -> Option<QuestionPaint> {
        self.questions
            .iter()
            .find(|view| view.sequence == sequence)
            .copied()
    }

    fn question_view(&self, sequence: u64) -> Option<form::Viewport> {
        self.question(sequence).map(|view| view.view)
    }

    pub(super) fn question_view_current(
        &self,
        sequence: u64,
        form: &QuestionForm,
        draft: Option<&questions::Draft>,
        writable: bool,
    ) -> Option<form::Viewport> {
        let painted = self.question(sequence)?;
        let current = QuestionLayoutKey::new(painted.view.area.width, form, draft, writable);
        (painted.key == current).then_some(painted.view)
    }

    pub(super) fn question_width(&self, sequence: u64) -> Option<u16> {
        if let Some(view) = self.question_view(sequence) {
            return Some(view.area.width);
        }
        let index = self
            .ranges
            .binary_search_by_key(&sequence, |r| r.sequence)
            .ok()?;
        self.ranges[index].question?;
        Some(history_body(self.history).0.width)
    }

    pub(super) fn visible_answers(&self) -> impl Iterator<Item = u64> + '_ {
        self.hits.iter().filter_map(|&(_, hit)| match hit {
            Hit::QuestionAnswer(sequence) => Some(sequence),
            _ => None,
        })
    }

    pub(super) fn oldest_question(&self) -> Option<&questions::Target> {
        self.oldest.as_ref().map(|(target, _)| target)
    }

    pub(super) fn queue_question_reveal(&mut self, sequence: u64) {
        self.pending_question_reveal = Some(QuestionReveal {
            sequence,
            control: None,
        });
    }

    pub(super) fn keep_question_control_visible(
        &mut self,
        sequence: u64,
        control: questions::Control,
    ) {
        if self
            .pending_question_reveal
            .is_none_or(|pending| pending.sequence != sequence || pending.control.is_some())
        {
            self.pending_question_reveal = Some(QuestionReveal {
                sequence,
                control: Some(control),
            });
        }
    }
    pub(super) fn clear_question_reveal(&mut self) {
        self.pending_question_reveal = None;
    }

    pub(super) fn member_page_rows(&self) -> usize {
        self.member_page_rows
    }

    pub(super) fn members_max_scroll(&self) -> usize {
        self.members_max_scroll
    }

    pub(super) fn composer_width(&self) -> u16 {
        self.composer_width
    }

    /// Whether the painted composer has rows outside the viewport.
    pub(super) fn composer_scrollable(&self) -> bool {
        self.composer
            .zip(self.composer_text.as_ref())
            .is_some_and(|(composer, text)| text.lines.len() > usize::from(composer.rows))
    }

    /// Whether the painted composer has space to inspect staged file rows.
    pub(super) fn file_rows_visible(&self) -> bool {
        self.composer.is_some_and(|composer| {
            composer.area.width != 0 && composer.area.height > composer.input.height
        })
    }

    pub(super) fn completion_capacity(&self) -> usize {
        self.completion_capacity
    }

    fn anchor_at(&self, start: usize) -> Option<Anchor> {
        let index = self
            .ranges
            .partition_point(|range| range.start <= start)
            .checked_sub(1)?;
        let range = &self.ranges[index];
        Some(Anchor {
            sequence: range.sequence,
            line: start - range.start,
        })
    }

    pub(super) fn scroll(&mut self, delta: isize) -> Option<(Anchor, bool)> {
        let start = self.start.saturating_add_signed(delta).min(self.tail);
        let anchor = self.anchor_at(start)?;
        let boundary = if delta < 0 {
            start == 0
        } else {
            start == self.tail
        };
        if start != self.start {
            self.clear_selection();
            self.questions.clear();
            self.hits
                .retain(|(_, hit)| !matches!(hit, Hit::QuestionForm(_) | Hit::QuestionAnswer(_)));
            if matches!(self.button_press, Some((_, Hit::QuestionAnswer(_)))) {
                self.button_press = None;
            }
        }
        self.start = start;
        Some((anchor, boundary))
    }

    fn invalidate_control_faces(&mut self) {
        self.controls_key = None;
        self.painted_buttons.fill(None);
        for reference in &mut self.references {
            reference.presentation = None;
        }
        self.picker_face = None;
    }

    fn begin(&mut self, key: PaintKey, theme: &Theme) {
        std::mem::swap(&mut self.rows, &mut self.previous_rows);
        self.rows.clear();
        self.key = Some(key);
        self.cards.clear_visible();
        self.references.clear();
        self.draft_references.clear();
        self.outer = key.outer;
        self.history = Rect::default();
        self.completion_capacity = 0;
        self.mention_visible = false;
        self.unnamed_mention = false;
        self.member_page_rows = 0;
        self.members_max_scroll = 0;
        self.composer_width = 1;
        self.composer = None;
        self.composer_dirty = false;
        self.composer_view = false;
        self.composer_text = None;
        self.upload_status = None;
        self.ranges.clear();
        self.questions.clear();
        self.initial_question_focus = None;
        self.oldest = None;
        self.rendered.clear();
        self.hits.clear();
        self.invalidate_control_faces();
        self.picker_menu = None;
        self.picker_feedback = None;
        self.row_highlights = [None; 2];
        self.inlays.clear();
        self.inlay_mask = None;
        self.images.reset();
        self.widget.begin();
        self.widget.set_theme(theme);
        self.start = 0;
        self.tail = 0;
        self.surface.paint(key.size, Vec::new(), None);
        let frame = &mut self.surface.frame;
        clear(
            frame,
            Rect {
                x: 0,
                y: 0,
                width: key.size.cols,
                height: key.size.rows,
            },
        );
        let (fg, bg) = theme.defaults();
        frame.foreground = fg;
        frame.background = bg;
        frame.palette.clear();
        let style = card_style(theme, Role::Base, key.backgrounds[2]);
        for cell in frame.rows.iter_mut().flat_map(|row| &mut row.cells) {
            cell.style.clone_from(&style);
        }
    }

    fn line(&mut self, theme: &Theme, rect: Rect, value: &str, role: Role, selected: bool) {
        self.styled_line(rect, value, role_style(theme, role, selected), selected);
    }

    fn card_line(
        &mut self,
        theme: &Theme,
        rect: Rect,
        value: &str,
        role: Role,
        selected: bool,
        background: ColorSource,
    ) {
        if selected {
            self.styled_line(rect, value, theme.selected_style(role), true);
        } else {
            self.styled_line(rect, value, &card_style(theme, role, background), false);
        }
    }

    fn styled_line(&mut self, rect: Rect, value: &str, style: &Style, selected: bool) {
        if rect.height > 0 && rect.width > 0 {
            let frame = &mut self.surface.frame;
            let value = window::fit(value, rect.width);
            text(frame, rect.x, rect.y, &value, selected);
            style_cells(frame, rect.x, rect.y, text_width(&value) as u16, style);
        }
    }

    fn repaint_upload_status(&mut self, theme: &Theme, background: ColorSource) {
        if let (Some(bounds), Some(progress)) = (self.upload_status, self.upload_progress) {
            clear(&mut self.surface.frame, bounds);
            self.fill_card(theme, bounds, background);
            self.card_line(
                theme,
                bounds,
                &progress.label(),
                Role::Info,
                false,
                background,
            );
        }
    }

    fn fill_card(&mut self, theme: &Theme, body: Rect, background: ColorSource) {
        let style = card_style(theme, Role::Base, background);
        for y in body.y..body.y + body.height {
            style_cells(&mut self.surface.frame, body.x, y, body.width, &style);
        }
    }

    fn inlay(
        &mut self,
        theme: &Theme,
        outer: Rect,
        background: ColorSource,
        accent: Option<u8>,
    ) -> Rect {
        let mut body = window::content(outer.size(self.surface.frame.size));
        body.x += outer.x;
        body.y += outer.y;
        if body != outer {
            self.inlays.push((outer, body, accent));
        }
        self.fill_card(theme, body, background);
        body
    }

    fn channels_button(
        &mut self,
        theme: &Theme,
        bounds: Rect,
        label: &str,
        background: Option<ColorSource>,
    ) {
        if let Some(background) = background {
            self.card_line(theme, bounds, label, Role::Info, false, background);
        } else {
            self.line(theme, bounds, label, Role::Info, false);
        }
        self.target(bounds, Hit::OpenChannels);
    }

    fn target(&mut self, rect: Rect, hit: Hit) {
        if rect.height > 0 && rect.width > 0 {
            self.hits.push((rect, hit));
        }
    }

    fn clear_selection(&mut self) {
        self.selection = None;
        self.selection_spans.clear();
        self.copy_selection = false;
    }

    fn selection_point(
        &self,
        entries: &VecDeque<Entry>,
        x: u16,
        y: u16,
        begin: bool,
    ) -> Option<Point> {
        let index = match self.rows.binary_search_by_key(&y, |row| row.y) {
            Ok(index) => index,
            Err(_) if begin => return None,
            Err(index) => {
                match (
                    index.checked_sub(1).and_then(|i| self.rows.get(i)),
                    self.rows.get(index),
                ) {
                    (Some(before), Some(after)) if y - before.y > after.y - y => index,
                    (Some(_), _) => index - 1,
                    (None, Some(_)) => index,
                    (None, None) => return None,
                }
            }
        };
        let row = self.rows[index];
        let left = row.x + row.prefix;
        if begin && (!self.history.contains(x, y) || x < left) {
            return None;
        }
        if left == row.end {
            return Some(Point {
                row: index,
                start: left,
                end: left,
            });
        }
        let x = x.clamp(left, row.end - 1);
        let (start, end, _) = row_glyphs(row.text(entries)?, row.x).find(|&(_, end, _)| x < end)?;
        Some(Point {
            row: index,
            start,
            end,
        })
    }

    fn update_selection_spans(&mut self) {
        self.selection_spans.clear();
        let Some(selection) = self.selection.as_ref() else {
            return;
        };
        let (lo, hi) = selection.bounds();
        if lo == hi {
            return;
        }
        for (index, row) in self.rows.iter().enumerate().take(hi.row + 1).skip(lo.row) {
            let (start, end) = row.selected_columns(index, lo, hi);
            if start < end {
                self.selection_spans.push(SelectionSpan {
                    row: row.y,
                    start,
                    end,
                });
            }
        }
    }
}

impl HistoryRow {
    fn selected_columns(self, index: usize, lo: Point, hi: Point) -> (u16, u16) {
        let start = if lo.row == index {
            lo.start
        } else {
            self.x + self.prefix
        };
        let end = if hi.row == index { hi.end } else { self.end };
        (start, end)
    }
}

impl Chat {
    /// Whether the composed height has room for the composer, before painting it.
    pub(super) fn composer_fits(&self) -> bool {
        let Some(rows) = self.rows else {
            return true;
        };
        let fits = |status| {
            let (catalog, detail) = status_rows(rows, self.catalog_error.is_some(), status);
            composer_fits(rows, catalog + detail)
        };
        fits(true)
            || fits(false)
                && self.active.as_ref().is_none_or(|active| {
                    let new = self
                        .catalog
                        .get(&active.id)
                        .map_or(0, |summary| active.history.unread(summary));
                    thread_status(
                        self.sends.get(&active.id),
                        self.drafts.get(&active.id),
                        active.history.error.as_deref(),
                        new,
                        active.history.behind(new),
                        self.file_guard.is_some(),
                        || Cow::Borrowed(""),
                    )
                    .is_none()
                })
    }

    /// Whether the captured pointer press belongs to the Send button.
    pub(in crate::app) fn pressed_send(&self) -> bool {
        self.paint
            .button_press
            .is_some_and(|(_, hit)| hit == Hit::Send)
    }

    /// Build the deferred draft movement for a wheel notch over an overflowing composer.
    pub(in crate::app) fn composer_scroll_edit(
        &self,
        x: u16,
        y: u16,
        button: bkpr_protocol::MouseButton,
        read_only: bool,
    ) -> Option<super::ComposerEdit<'static>> {
        use bkpr_protocol::MouseButton as B;
        if !matches!(button, B::WheelUp | B::WheelDown)
            || self.paint.hit(x, y) != Some(Hit::Composer)
            || !self.paint.composer_scrollable()
            || !self.can_target_draft(read_only)
        {
            return None;
        }
        let width = usize::from(self.paint.composer_width());
        let rows = self
            .paint
            .composer
            .map_or(1, |composer| usize::from(composer.rows));
        let delta = if button == B::WheelUp { -1 } else { 1 };
        Some(super::ComposerEdit::Wheel(width, rows, delta))
    }

    /// Apply a wheel notch over an overflowing composer without rebuilding chat history.
    pub(in crate::app) fn composer_wheel(
        &mut self,
        x: u16,
        y: u16,
        button: bkpr_protocol::MouseButton,
        read_only: bool,
    ) -> bool {
        let Some(edit) = self.composer_scroll_edit(x, y, button, read_only) else {
            return false;
        };
        let super::ComposerEdit::Wheel(width, rows, delta) = edit else {
            return false;
        };
        if let Some(draft) = self.draft()
            && draft.scroll_vertical(width, rows, delta)
        {
            self.redraw_composer_view();
        }
        true
    }

    /// Absolute bounds of the painted composer, with chat overlays excluded.
    pub(in crate::app) fn composer_drop_rect(&self) -> Option<Rect> {
        if !self.can_target_draft(false) {
            return None;
        }
        let area = self.paint.composer?.area;
        (area.width != 0).then_some(Rect {
            x: self.paint.outer.x + area.x,
            y: self.paint.outer.y + area.y,
            ..area
        })
    }

    pub(in crate::app) fn captured_divider(&self) -> Option<Rect> {
        let axis = self.divider_drag?;
        self.paint.hits.iter().find_map(|&(rect, hit)| {
            (hit == Hit::Divider(axis)).then_some(Rect {
                x: self.paint.outer.x + rect.x,
                y: self.paint.outer.y + rect.y,
                ..rect
            })
        })
    }

    pub(in crate::app) fn picker_surface(&self) -> Option<(Rect, &Frame)> {
        let rect = self.paint.picker_menu?.outer();
        Some((
            Rect {
                x: self.paint.outer.x + rect.x,
                y: self.paint.outer.y + rect.y,
                ..rect
            },
            &self.paint.picker_popup.frame,
        ))
    }

    pub(in crate::app) fn inlays(&self) -> &[(Rect, Rect, Option<u8>)] {
        &self.paint.inlays
    }

    pub(in crate::app) fn set_graphical_inlays(&mut self, mask: u8, theme: &Theme) {
        let paint = &mut self.paint;
        if paint.inlay_mask == Some(mask) {
            return;
        }
        paint.inlay_mask = Some(mask);
        paint.invalidate_control_faces();
        let parent = paint.key.expect("painted chat").backgrounds[2];
        let mut border_rows = Vec::new();
        let mut plain = [Rect::default(); 4];
        let mut count = 0;
        for (index, &(outer, _, _)) in paint.inlays.iter().enumerate() {
            if mask & (1 << index) == 0 {
                plain[count] = outer;
                count += 1;
            }
            let bottom = outer.y + outer.height - 1;
            let right = outer.x + outer.width - 1;
            border_rows.extend([
                row(outer.x, outer.y, outer.width),
                row(outer.x, bottom, outer.width),
            ]);
            for y in outer.y + 1..bottom {
                border_rows.extend([row(outer.x, y, 1), row(right, y, 1)]);
            }
        }
        for rect in border_rows {
            clear(&mut paint.surface.frame, rect);
            paint.fill_card(theme, rect, parent);
        }
        let mut lines = Vec::new();
        let panes: Vec<_> = plain[..count]
            .iter()
            .map(|&rect| (rect, window::PaneChrome::Normal))
            .collect();
        window::pane_border_rows(paint.surface.frame.size, &panes, &mut lines);
        for (rect, label, _) in lines {
            paint.card_line(theme, rect, &label, Role::Border, false, parent);
        }
    }
    pub(in crate::app) fn redraw(&mut self) {
        self.paint.key = None;
    }

    /// Repaint the draft without rebuilding the thread when its layout is unchanged.
    pub(super) fn redraw_composer(&mut self) {
        self.paint.composer_dirty = true;
        self.paint.composer_view = false;
    }

    fn redraw_composer_view(&mut self) {
        self.paint.composer_dirty = true;
        self.paint.composer_view = true;
    }

    pub(in crate::app) fn hover_channel(&mut self, pointer: Option<(u16, u16)>) {
        let hovered = pointer.and_then(|(x, y)| {
            let outer = self.paint.outer;
            if outer.contains(x, y)
                && !self.editor_open()
                && let Some(Hit::Channel(index)) = self.paint.hit(x - outer.x, y - outer.y)
            {
                self.ids.get(index)
            } else {
                None
            }
        });
        if self.paint.hovered_channel.as_ref() != hovered {
            self.paint.hovered_channel = hovered.cloned();
            self.redraw();
        }
    }

    pub(in crate::app) fn update_button_pointer(&mut self, point: Option<(u16, u16)>) {
        let outer = self.paint.outer;
        let pointer = point
            .filter(|&(x, y)| outer.contains(x, y))
            .map(|(x, y)| (x - outer.x, y - outer.y));
        if self.paint.cards.hovered(self.paint.button_pointer) != self.paint.cards.hovered(pointer)
        {
            self.redraw();
        }
        self.paint.button_pointer = pointer;
        let cell = self.paint.widget_cell(pointer);
        self.paint.widget.chat_pointer(cell);
    }

    /// Retarget a stationary pointer only after its new placement has been submitted.
    pub(in crate::app) fn widgets_submitted(&mut self, surfaces: &[&str]) {
        self.paint.widget.submitted(surfaces);
        let cell = self.paint.widget_cell(self.paint.button_pointer);
        self.paint.widget.chat_pointer(cell);
    }

    pub(in crate::app) fn widget_wake_fds(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        self.paint.widget.wake_fds()
    }

    pub(in crate::app) fn widgets(&mut self) -> &mut inline_widget::InlineWidgets {
        &mut self.paint.widget
    }

    /// Offer widgets as `support` allows. Posts already on screen may gain or lose Run.
    pub(in crate::app) fn offer_widgets(&mut self, support: &inline_widget::Support) {
        if self.paint.widget.set_support(support) {
            self.redraw();
        }
    }

    /// The widget under the pointer.
    pub(in crate::app) fn hovered_widget(&self) -> Option<inline_widget::Key> {
        Some(self.paint.widget_cell(self.paint.button_pointer)?.0)
    }

    /// Live mounts in the history or, when supplied, the viewer's content area.
    pub(in crate::app) fn widget_surfaces(
        &self,
        viewer: Option<Rect>,
        theme: &Theme,
        host: &bkpr_tui_framework::ColorProbe,
    ) -> impl Iterator<Item = bkpr_tui_framework::Surface<'_>> {
        let matching = viewer.is_some() == self.paint.widget.maximized().is_some();
        let body = viewer.unwrap_or_else(|| self.history_area());
        self.paint
            .widget
            .surfaces(body, theme, host)
            .filter(move |_| matching)
    }

    /// Take the widgets' latest frames.
    pub(in crate::app) fn poll_widget(
        &mut self,
        transports: &mut Vec<bkpr_tui_framework::PreparedTransport>,
        fenced: bool,
    ) {
        if self.paint.widget.poll_with_fence(transports, fenced) {
            self.redraw();
        }
    }

    fn toggle_widget(&mut self, key: inline_widget::Key, running: bool) {
        if running {
            self.paint.widget.retire(key);
        } else if let Some(active) = &self.active
            && let Some(entry) = active
                .history
                .entries
                .iter()
                .find(|entry| entry.sequence() == key.sequence)
            && let Some(&Some(slot)) = entry.inline_files.get(key.image)
        {
            let file = &entry.message.attachments[slot];
            self.paint.widget.start(key, &active.id, file);
        }
        self.redraw();
    }

    /// Retire old index-based hits before a removal shifts file rows.
    pub(super) fn invalidate_file_buttons(&mut self) {
        self.paint
            .hits
            .retain(|(_, hit)| !matches!(hit, Hit::RemoveFile(_)));
        self.cancel_button_press();
    }

    pub(in crate::app) fn press_button(&mut self) -> bool {
        self.paint.button_press = self
            .paint
            .button_pointer
            .and_then(|point| self.paint.button_at(point));
        if matches!(self.paint.button_press, Some((_, Hit::Widget(_))))
            && let Some(cell) = self.paint.widget_cell(self.paint.button_pointer)
        {
            self.paint.widget.press(cell);
        }
        self.paint.button_press.is_some()
    }

    pub(super) fn invalidate_picker_hits(&mut self) {
        self.paint
            .hits
            .retain(|(_, hit)| !matches!(hit, Hit::PickerOption(_) | Hit::PickerBody));
        self.paint.picker_menu = None;
        self.paint.button_press = None;
    }

    pub(super) fn invalidate_roster_hits(&mut self) {
        self.paint
            .hits
            .retain(|(_, hit)| !matches!(hit, Hit::Mention(_)));
        self.paint.button_press = None;
        self.paint.completion_capacity = 0;
        self.invalidate_picker_hits();
    }

    fn released_button_hit(&self) -> Option<Hit> {
        let (surface, hit) = self.paint.button_press?;
        let current = self
            .paint
            .button_pointer
            .and_then(|point| self.paint.button_at(point));
        (current == Some((surface, hit))).then_some(hit)
    }

    pub(in crate::app) fn released_file_edit(
        &self,
        read_only: bool,
    ) -> Option<super::ComposerEdit<'static>> {
        let Hit::RemoveFile(index) = self.released_button_hit()? else {
            return None;
        };
        self.draft_file_removal(index, read_only)
    }

    pub(in crate::app) fn composer_completion_at(
        &self,
        x: u16,
        y: u16,
        read_only: bool,
    ) -> Option<super::ComposerEdit<'static>> {
        let Hit::Mention(index) = self.paint.hit(x, y)? else {
            return None;
        };
        self.composer_completion_edit(Some(index), read_only)
    }

    pub(in crate::app) fn release_button(&mut self, read_only: bool) -> super::Effect {
        let hit = self.released_button_hit();
        self.paint.button_press = None;
        let cell = self.paint.widget_cell(self.paint.button_pointer);
        self.paint.widget.chat_release(cell);
        if let Some(hit) = hit {
            if let Hit::FileAction(key, action) = hit {
                return self.activate_file(key, action);
            }
            if let Hit::FileReference(key) = hit {
                return self.open_file_reference(key);
            }
            if let Hit::PickerOption(index) = hit {
                return self.choose_picker(index, read_only);
            }
            use crate::keyguide::ChatAction;
            match hit {
                Hit::OldestQuestion => return self.jump_oldest_question(true),
                Hit::QuestionAnswer(sequence) => return self.follow_question_answer(sequence),
                Hit::Attach => self.start_attach(read_only),
                Hit::Send => {
                    self.redraw();
                    return self.send(false, read_only);
                }
                Hit::RemoveFile(index) => self.remove_draft_file(index, read_only),
                Hit::WidgetControl { key, running, .. } => self.toggle_widget(key, running),
                Hit::WidgetMaximize { key, .. } => {
                    return super::Effect::MaximizeWidget(key);
                }
                Hit::CancelUpload if self.supports(ChatAction::CancelUpload, read_only) => {
                    self.cancel_composer_upload();
                }
                Hit::RetryPost if self.supports(ChatAction::Retry, read_only) => {
                    self.redraw();
                    return self.send(true, read_only);
                }
                _ => self.activate_button(hit, read_only),
            }
        }
        super::Effect::None
    }

    pub(in crate::app) fn cancel_button_press(&mut self) {
        self.paint.button_press = None;
        self.paint.widget.chat_release(None);
        self.update_button_pointer(None);
    }

    fn paint_control_faces(
        &mut self,
        effects: &mut Frame,
        theme: &Theme,
        graphics: &crate::chrome_graphics::ChromeGraphics,
    ) {
        use crate::chrome_graphics::FormControlFace;
        let attending = self.is_attending() && self.path_prompt.is_none();
        let paint = &mut self.paint;
        let key = ControlsPaintKey {
            pointer: paint.button_pointer,
            press: paint.button_press,
            picker: self.picker.map(|(picker, _)| picker),
            sources: graphics.chat_control_sources(),
        };
        // Composer-only clears restore caption cells without touching placements.
        if paint.controls_key == Some(key) && effects.size == paint.surface.frame.size {
            return;
        }
        paint.controls_key = Some(key);
        let mut place = graphics.form_control_painter();
        effects.size = paint.surface.frame.size;
        effects.images.clear();
        effects.placements.clear();
        if let Some(active) = &self.active {
            for target in &mut paint.references {
                let ReferencePaint {
                    rect,
                    key,
                    entry,
                    presentation,
                } = target;
                let rect = *rect;
                let reference = &active.history.entries[*entry].references[key.slot];
                let mut state = ButtonState::at(
                    rect,
                    paint.button_pointer,
                    paint.button_press == Some((rect, Hit::FileReference(*key))),
                );
                if state == ButtonState::Idle && paint.cards.focus == Some((*key, REFERENCE_ACTION))
                {
                    state = ButtonState::Hover;
                }
                let graphical = place(effects, rect, state, reference_face(reference.kind));
                if *presentation != Some((state, graphical)) {
                    reference.paint(&mut paint.surface.frame, theme, rect, state, graphical);
                    *presentation = Some((state, graphical));
                }
            }
            if let Some(draft) = self.drafts.get(&active.id) {
                for reference in &mut paint.draft_references {
                    let DraftReferenceKey {
                        rect, slot, kind, ..
                    } = reference.key;
                    let graphical = place(effects, rect, ButtonState::Idle, reference_face(kind));
                    if reference.graphical != graphical {
                        reference.graphical = graphical;
                        let caption =
                            draft.reference_label(slot, usize::from(paint.composer_width));
                        reference.paint(&mut paint.surface.frame, theme, draft, caption);
                    }
                }
            }
        }
        let question_focus = paint
            .key
            .filter(|key| key.focused && attending && paint.picker_menu.is_none())
            .and(self.questions.focus);
        for &(rect, hit) in &paint.hits {
            if let Some((index, label)) = hit.button() {
                let state = ButtonState::at(
                    rect,
                    paint.button_pointer,
                    paint.button_press == Some((rect, hit)),
                );
                let graphical = place(effects, rect, state, FormControlFace::Action);
                let presentation = Some((state, graphical));
                if paint.painted_buttons[index] != presentation {
                    Button::new(label).paint(
                        &mut paint.surface.frame,
                        rect,
                        theme.style(Role::Accent),
                        state,
                        graphical,
                    );
                    paint.painted_buttons[index] = presentation;
                }
            } else {
                let label = match hit {
                    Hit::OldestQuestion => paint.oldest.as_ref().map(|(_, label)| label.as_str()),
                    Hit::QuestionAnswer(sequence) => self.active.as_ref().and_then(|active| {
                        let entries = &active.history.entries;
                        let index = entries
                            .binary_search_by_key(&sequence, Entry::sequence)
                            .ok()?;
                        entries[index].answer_link.as_ref().map(AnswerLink::caption)
                    }),
                    _ => None,
                };
                if let Some(label) = label {
                    let mut state = ButtonState::at(
                        rect,
                        paint.button_pointer,
                        paint.button_press == Some((rect, hit)),
                    );
                    if let Hit::QuestionAnswer(sequence) = hit
                        && question_focus == Some(QuestionFocus::Answer(sequence))
                        && state == ButtonState::Idle
                    {
                        state = ButtonState::Hover;
                    }
                    let graphical = place(effects, rect, state, FormControlFace::Action);
                    let button = if hit == Hit::OldestQuestion {
                        oldest_button(label)
                    } else {
                        Button::new(label)
                    };
                    button.paint(
                        &mut paint.surface.frame,
                        rect,
                        theme.style(Role::Accent),
                        state,
                        graphical,
                    );
                }
            }
        }
        if let Some(active) = &self.active {
            paint_question_forms(
                paint,
                theme,
                active,
                &self.questions,
                question_focus,
                |rect, state, face| {
                    let face = match face {
                        FormFace::Field { focused } => FormControlFace::Recessed { focused },
                        FormFace::Choice { choice, .. } => choice.into(),
                    };
                    place(effects, rect, state, face)
                },
            );
        }
        if !paint.cards.visible.is_empty() {
            let backdrop = paint.key.expect("painted cards").backgrounds[0];
            let mut context = graphics.render_context(
                &mut paint.surface.frame,
                effects,
                theme,
                backdrop,
                1_000_000,
            );
            paint
                .cards
                .chrome(&mut context, paint.button_pointer, paint.button_press);
        }
        let trigger = paint.hits.iter().find_map(|&(rect, hit)| match hit {
            Hit::Assign => Some((rect, Picker::Assign)),
            Hit::Invite => Some((rect, Picker::Invite)),
            _ => None,
        });
        if let Some((trigger, picker)) = trigger
            && let Some(PaintKey {
                backgrounds: [background, ..],
                ..
            }) = paint.key
        {
            let open = self.picker.is_some_and(|(open, _)| open == picker);
            let state = ButtonState::at(
                trigger,
                paint.button_pointer,
                open || paint.button_press == Some((trigger, picker.hit())),
            );
            let graphical = place(effects, trigger, state, FormControlFace::Neutral);
            if paint.picker_face != Some((state, graphical)) {
                let (_, text, _) = Dropdown::new(&[(0, picker.label())])
                    .trigger_with_face(trigger, 0, open, graphical);
                paint.card_line(theme, trigger, &text, Role::Accent, false, background);
                paint.picker_face = Some((state, graphical));
            }
        }
    }

    /// Finish the painted chat using its dedicated, retained effects frame.
    pub(in crate::app) fn paint_buttons(
        &mut self,
        effects: &mut Frame,
        theme: &Theme,
        graphics: &crate::chrome_graphics::ChromeGraphics,
    ) {
        self.paint_control_faces(effects, theme, graphics);
        let paint = &mut self.paint;
        if let Some(layout) = paint.picker_menu
            && let Some((picker, cursor)) = self.picker
        {
            let active = self.active.as_ref().expect("picker roster");
            let hover = paint
                .button_pointer
                .and_then(|point| match paint.hit(point.0, point.1) {
                    Some(Hit::PickerOption(index)) => Some(index),
                    _ => None,
                });
            let outer = layout.outer();
            let size = outer.size(paint.surface.frame.size);
            let popup = &mut paint.picker_popup;
            if popup.frame.size != size {
                popup.paint(size, Vec::new(), None);
            }
            popup.frame.images.clear();
            popup.frame.placements.clear();
            let body = layout.bounds();
            let graphical = outer != body
                && graphics.decorate_window_in_clipped(
                    &mut popup.frame,
                    Rect {
                        x: 0,
                        y: 0,
                        ..outer
                    },
                    true,
                    4096,
                    &[Rect {
                        x: body.x - outer.x,
                        y: body.y - outer.y,
                        ..body
                    }],
                );
            let rim = if graphical {
                window::PopupRim::Fill
            } else {
                let [neutral, composer, _] = paint.key.expect("painted chat").backgrounds;
                let backdrop = paint
                    .inlays
                    .iter()
                    .find(|&&(_, card, _)| {
                        card.contains(outer.x, outer.y)
                            && card.contains(outer.x + outer.width - 1, outer.y + outer.height - 1)
                    })
                    .map_or(ColorSource::Default, |&(_, _, accent)| {
                        if accent.is_some() { composer } else { neutral }
                    });
                window::PopupRim::between(theme.background(Role::Base, false), backdrop)
            };
            if paint.picker_feedback != Some((rim, hover)) {
                if let Some(choices) = picker
                    .choices(active, &self.candidates)
                    .filter(|choices| !choices.is_empty())
                {
                    Dropdown::new(choices).on_base_surface().paint_popup(
                        popup,
                        layout,
                        usize::MAX,
                        (cursor, hover),
                        theme,
                        rim,
                    );
                } else {
                    let label = picker_status_label(picker, active, &self.candidates);
                    let selected = if picker.failed(active, &self.candidates) {
                        0
                    } else {
                        usize::MAX
                    };
                    Dropdown::new(&[(0, label)]).on_base_surface().paint_popup(
                        popup,
                        layout,
                        usize::MAX,
                        (selected, hover),
                        theme,
                        rim,
                    );
                }
                paint.picker_feedback = Some((rim, hover));
            }
        }
    }

    /// Chat cells own the message body, including code fills and history selections.
    pub(in crate::app) fn decoration_cutouts(&self) -> impl Iterator<Item = Rect> {
        let (body, _) = history_body(self.paint.history);
        self.paint
            .row_highlights
            .into_iter()
            .flatten()
            .chain((body.width != 0 && body.height != 0).then_some(body))
    }

    pub(in crate::app) fn geometry(&self) -> Rect {
        self.paint.outer
    }

    fn history_area(&self) -> Rect {
        let history = self.paint.history;
        Rect {
            x: self.paint.outer.x + history.x,
            y: self.paint.outer.y + history.y,
            ..history
        }
    }

    pub(in crate::app) fn image_surfaces(&self) -> impl Iterator<Item = (Rect, &str, &Frame)> {
        let area = self.history_area();
        self.paint
            .images
            .surfaces()
            .map(move |(id, frame)| (area, id, frame))
    }

    pub(in crate::app) fn image_at(&self, (x, y): (u16, u16)) -> Option<Arc<Image>> {
        let area = self.history_area();
        if !area.contains(x, y) {
            return None;
        }
        self.paint
            .images
            .hit_test(f32::from(x - area.x) + 0.5, f32::from(y - area.y) + 0.5)
    }

    /// Hit only text in the current painted channel history, leaving typing to the composer.
    pub(in crate::app) fn begin_history_selection(
        &mut self,
        outer: Rect,
        screen: Size,
        x: u16,
        y: u16,
    ) -> bool {
        self.clear_history_selection();
        let Some(anchor) = self.history_point(outer, screen, x, y, true) else {
            return false;
        };
        self.paint.selection = Some(HistorySelection {
            anchor,
            head: anchor,
            dragging: true,
        });
        true
    }

    /// Continue a captured gesture; a nonempty release authorizes automatic copy.
    pub(in crate::app) fn drag_history_selection(
        &mut self,
        outer: Rect,
        screen: Size,
        x: u16,
        y: u16,
        release: bool,
    ) -> bool {
        if !self
            .paint
            .selection
            .as_ref()
            .is_some_and(|selection| selection.dragging)
        {
            return false;
        }
        let Some(head) = self.history_point(outer, screen, x, y, false) else {
            self.clear_history_selection();
            return false;
        };
        let selection = self.paint.selection.as_mut().expect("captured selection");
        selection.dragging = !release;
        if selection.head != head {
            selection.head = head;
            self.paint.update_selection_spans();
        }
        release && self.can_copy_history()
    }

    fn history_point(
        &self,
        outer: Rect,
        screen: Size,
        x: u16,
        y: u16,
        begin: bool,
    ) -> Option<Point> {
        let paint = &self.paint;
        if self.editor.is_some()
            || paint.outer != outer
            || paint.surface.frame.size != outer.size(screen)
        {
            return None;
        }
        paint.selection_point(
            &self.active.as_ref()?.history.entries,
            x.saturating_sub(outer.x),
            y.saturating_sub(outer.y),
            begin,
        )
    }

    /// The compositor applies the same selection annotation as for native panes.
    pub(in crate::app) fn history_selection_spans(&self) -> &[SelectionSpan] {
        &self.paint.selection_spans
    }

    /// Discard the range and any export not yet written by the terminal loop.
    pub(in crate::app) fn clear_history_selection(&mut self) {
        self.paint.clear_selection();
    }

    /// A completed and still visible nonempty body range can be copied again.
    pub(in crate::app) fn can_copy_history(&self) -> bool {
        self.is_attending()
            && !self.paint.selection_spans.is_empty()
            && self
                .paint
                .selection
                .as_ref()
                .is_some_and(|selection| !selection.dragging)
    }

    /// Retain one local copy request until the current projection has been painted.
    pub(in crate::app) fn request_history_copy(&mut self) {
        self.paint.copy_selection = self.can_copy_history();
    }

    /// Drop the queued write without changing the retained selection.
    pub(in crate::app) fn cancel_history_copy(&mut self) {
        self.paint.copy_selection = false;
    }

    /// Take the rendered text, preserving logical row joins without copying gutters.
    pub(in crate::app) fn take_history_copy(
        &mut self,
        limit: usize,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        if !std::mem::take(&mut self.paint.copy_selection) || !self.can_copy_history() {
            return Ok(None);
        }
        let Some(entries) = self.active.as_ref().map(|active| &active.history.entries) else {
            return Ok(None);
        };
        let (lo, hi) = self
            .paint
            .selection
            .as_ref()
            .expect("completed selection")
            .bounds();
        let mut result = Vec::new();
        let mut previous: Option<(HistoryRow, Option<usize>)> = None;
        for (index, &row) in self
            .paint
            .rows
            .iter()
            .enumerate()
            .take(hi.row + 1)
            .skip(lo.row)
        {
            let Some(text) = row.text(entries) else {
                return Ok(None);
            };
            if let Some((prior, join_spaces)) = previous {
                let spaces = join_spaces
                    .filter(|_| prior.sequence == row.sequence && prior.offset + 1 == row.offset);
                let count = spaces.unwrap_or(1);
                check_copy_size(result.len() + count, limit)?;
                result.resize(
                    result.len() + count,
                    if spaces.is_some() { b' ' } else { b'\n' },
                );
            }
            let (start, end) = row.selected_columns(index, lo, hi);
            if index != lo.row {
                let prefix = text.copy_quote_prefix().as_bytes();
                check_copy_size(result.len() + prefix.len(), limit)?;
                result.extend_from_slice(prefix);
            }
            let join_spaces = text.join_spaces;
            for (left, right, glyph) in row_glyphs(text, row.x) {
                if right > end {
                    break;
                }
                if left >= start && (left < right || left > start) {
                    check_copy_size(result.len() + glyph.len(), limit)?;
                    result.extend_from_slice(glyph.as_bytes());
                }
            }
            previous = Some((row, join_spaces));
        }
        Ok(Some(result))
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::app) fn paint(
        &mut self,
        outer: Rect,
        screen: Size,
        theme: &Theme,
        read_only: bool,
        graphics: bool,
        focused: bool,
        backgrounds: [ColorSource; 3],
    ) {
        let size = outer.size(screen);
        let key = PaintKey {
            outer,
            size,
            theme: theme.revision(),
            read_only,
            graphics,
            focused,
            backgrounds,
        };
        let progress = self.upload_progress();
        if self.paint.key == Some(key)
            && (self.paint.upload_progress == progress
                || matches!(
                    (self.paint.upload_progress, progress),
                    (
                        Some(UploadProgress::Transferring { .. }),
                        Some(UploadProgress::Transferring { .. })
                    )
                ))
        {
            if self.paint.upload_progress != progress {
                self.paint.upload_progress = progress;
                self.paint.repaint_upload_status(theme, backgrounds[0]);
            }
            if !self.paint.composer_dirty {
                return;
            }
            let draft = self
                .active
                .as_ref()
                .and_then(|active| self.drafts.get(&active.id));
            if self.paint.composer_view
                && let Some(composer) = self
                    .paint
                    .composer
                    .filter(|composer| composer.stable_thread)
                && !draft_affects_thread(draft)
                && let Some(mut text) = self.paint.composer_text.take()
            {
                text.caret = text
                    .lines
                    .partition_point(|line| {
                        line.start <= draft.map_or(0, |draft| draft.input.cursor)
                    })
                    .saturating_sub(1);
                let paint = &mut self.paint;
                clear(&mut paint.surface.frame, composer.input);
                paint.fill_card(theme, composer.input, backgrounds[1]);
                paint_composer(paint, theme, backgrounds[1], composer, draft, &text);
                paint.composer_dirty = false;
                paint.composer_view = false;
                paint.composer_text = Some(text);
                return;
            }
            if let Some(composer) = self
                .paint
                .composer
                .filter(|composer| composer.stable_thread)
                && !draft_affects_thread(draft)
            {
                let mut wrap_width = self.paint.composer_width;
                let mut updated = composer;
                let mut text = None;
                let mut local = false;
                if composer.fallback_layout {
                    let current = resolve_composer_layout(
                        composer.layout_width,
                        composer.max_rows,
                        draft,
                        composer.primary_prompt,
                        composer.items,
                    );
                    let same = current.prompt == composer.prompt
                        && current.input_width == composer.input.width
                        && current.wrap_width == self.paint.composer_width
                        && current.scrollbar == composer.scrollbar
                        && current.rows == composer.rows
                        && current.min_rows == composer.min_rows
                        && current.min_wrap == composer.min_wrap
                        && current.side_wrap == composer.side_wrap
                        && current.controls == composer.controls;
                    if same {
                        wrap_width = current.wrap_width;
                        text = Some(current.text);
                        local = true;
                    }
                } else {
                    let current = ComposerText::new(draft, wrap_width);
                    let raw_rows = current.rows(composer.max_rows);
                    let rows = raw_rows.max(composer.min_rows);
                    let scrollbar = current.lines.len().max(1) > usize::from(rows);
                    let side = raw_rows < composer.min_rows
                        && composer.side_wrap.is_some_and(|width| {
                            draft.is_none_or(|draft| draft.fits_rows(width, 1))
                        });
                    local = rows == composer.rows
                        && !side
                        && !(wrap_width < 2 && draft.is_some_and(Draft::has_wide_grapheme));
                    let mut candidate_text = Some(current);
                    let mut candidate_scrollbar = scrollbar;
                    if local && scrollbar == composer.scrollbar {
                        if composer.scrollbar
                            && draft.is_none_or(|draft| {
                                draft.fits_rows(wrap_width.saturating_add(1), composer.rows)
                            })
                        {
                            let next_width = wrap_width.saturating_add(1);
                            let candidate = ComposerText::new(draft, next_width);
                            let candidate_rows =
                                candidate.rows(composer.max_rows).max(composer.min_rows);
                            let candidate_scroll =
                                candidate.lines.len().max(1) > usize::from(candidate_rows);
                            if candidate_rows == composer.rows && !candidate_scroll {
                                wrap_width = next_width;
                                candidate_text = Some(candidate);
                                candidate_scrollbar = false;
                            } else {
                                local = false;
                            }
                        }
                    } else if local {
                        let next_width = if scrollbar {
                            wrap_width.saturating_sub(1)
                        } else {
                            wrap_width.saturating_add(1)
                        };
                        if next_width < composer.min_wrap
                            || draft.is_some_and(|draft| next_width < draft.attachment_wrap())
                            || (next_width < 2 && draft.is_some_and(Draft::has_wide_grapheme))
                        {
                            local = false;
                        } else {
                            let candidate = ComposerText::new(draft, next_width);
                            let candidate_rows =
                                candidate.rows(composer.max_rows).max(composer.min_rows);
                            let candidate_scroll =
                                candidate.lines.len().max(1) > usize::from(candidate_rows);
                            if candidate_rows == composer.rows
                                && candidate_scroll != composer.scrollbar
                            {
                                wrap_width = next_width;
                                candidate_text = Some(candidate);
                                candidate_scrollbar = candidate_scroll;
                            } else {
                                local = false;
                            }
                        }
                    }
                    if local {
                        updated.scrollbar = candidate_scrollbar;
                        text = candidate_text;
                    }
                }
                if local {
                    let text = text.expect("resolved composer text");
                    let paint = &mut self.paint;
                    if updated.scrollbar != composer.scrollbar {
                        paint.composer_width = wrap_width;
                        paint.composer = Some(updated);
                    }
                    clear(&mut paint.surface.frame, composer.input);
                    paint.fill_card(theme, composer.input, backgrounds[1]);
                    paint_composer(paint, theme, backgrounds[1], updated, draft, &text);
                    paint.composer_dirty = false;
                    paint.composer_view = false;
                    paint.composer_text = Some(text);
                    return;
                }
            }
        }
        let geometry_changed = self.paint.outer != outer || self.paint.surface.frame.size != size;
        if geometry_changed {
            self.cancel_button_press();
            self.questions.cancel_pointer();
            self.paint.hovered_channel = None;
        }
        let focused_form = match self.questions.focus {
            Some(QuestionFocus::Form(sequence)) => Some(sequence),
            _ => None,
        };
        if geometry_changed
            && focused
            && let Some(sequence) = focused_form
            && let Some(control) = self.questions.interaction.focused
        {
            self.paint.keep_question_control_visible(sequence, control);
        }
        let old_question = focused_form
            .and_then(|sequence| self.paint.question(sequence))
            .map(QuestionPaint::geometry);
        let old_oldest = self.paint.oldest.take();
        let old_history = self.paint.history;
        self.paint.begin(key, theme);
        self.paint.upload_progress = progress;
        let composer_text = self.paint_contents(screen, key, theme);
        let new_question = focused_form
            .and_then(|sequence| self.paint.question(sequence))
            .map(QuestionPaint::geometry);
        if old_question != new_question || !focused {
            self.questions.cancel_pointer();
        }
        if let Some((sequence, control)) = self.paint.initial_question_focus.take()
            && focused_form == Some(sequence)
        {
            self.questions.interaction.focused = Some(control);
        }
        if let Some((rect, hit @ (Hit::OldestQuestion | Hit::QuestionAnswer(_)))) =
            self.paint.button_press
            && (!self.paint.hits.contains(&(rect, hit))
                || (hit == Hit::OldestQuestion
                    && old_oldest.as_ref().map(|(target, _)| target)
                        != self.paint.oldest_question()))
        {
            self.paint.button_press = None;
        }
        self.paint.widget.commit();
        self.cancel_stale_image_jobs();
        self.paint.cards.discard_hidden_focus();
        if let Some(text) = composer_text {
            let draft = self
                .active
                .as_ref()
                .and_then(|active| self.drafts.get(&active.id));
            let paint = &mut self.paint;
            let mut composer = paint.composer.expect("painted composer");
            composer.focused &= paint.cards.focus.is_none();
            paint.composer = Some(composer);
            paint_composer(paint, theme, backgrounds[1], composer, draft, &text);
            paint.composer_text = Some(text);
        }
        self.mount_picker(theme, backgrounds[0]);
        if geometry_changed
            || self.paint.history != old_history
            || self.paint.rows != self.paint.previous_rows
        {
            self.paint.clear_selection();
        }
    }

    fn mount_picker(&mut self, theme: &Theme, background: ColorSource) {
        let paint = &mut self.paint;
        let Some((trigger, picker)) = paint.hits.iter().find_map(|&(rect, hit)| match hit {
            Hit::Assign => Some((rect, Picker::Assign)),
            Hit::Invite => Some((rect, Picker::Invite)),
            _ => None,
        }) else {
            self.picker = None;
            return;
        };
        let open = self.picker.filter(|(open, _)| *open == picker);
        let (_, label, _) = Dropdown::new(&[(0, picker.label())]).trigger_with_face(
            trigger,
            0,
            open.is_some(),
            false,
        );
        paint.card_line(theme, trigger, &label, Role::Accent, false, background);
        let Some((_, index)) = open else { return };
        let active = self.active.as_ref().expect("picker owner");
        let viewport = Rect {
            x: 0,
            y: 0,
            width: paint.outer.width,
            height: paint.outer.height,
        };
        let choices = picker
            .choices(active, &self.candidates)
            .filter(|choices| !choices.is_empty());
        let anchor = Rect {
            width: trigger
                .width
                .max(self.candidates.label_width)
                .min(viewport.width),
            ..trigger
        };
        let anchor = Rect {
            x: anchor.x.min(viewport.width - anchor.width),
            ..anchor
        };
        let layout = if let Some(choices) = choices {
            Dropdown::new(choices).layout(anchor, viewport, index)
        } else {
            Dropdown::new(&[(0, "")]).layout(trigger, viewport, 0)
        };
        if let Some(layout) = layout {
            paint.picker_menu = Some(layout);
            paint.target(layout.outer(), Hit::PickerBody);
            let count = choices.map_or(
                usize::from(picker.failed(active, &self.candidates)),
                |choices| choices.len(),
            );
            for index in layout.indices().take_while(|&index| index < count) {
                if let Some(rect) = layout.row(index) {
                    paint.target(rect, Hit::PickerOption(index));
                }
            }
        }
    }

    fn paint_contents(
        &mut self,
        screen: Size,
        key: PaintKey,
        theme: &Theme,
    ) -> Option<ComposerText> {
        let PaintKey {
            outer,
            size,
            read_only,
            graphics,
            focused,
            backgrounds: [list_background, composer_background, _],
            ..
        } = key;
        self.images.start_frame();
        self.images_wanted.clear();
        let assignment_pending = self.assignment_pending();
        let invite_available = self.can_picker(Picker::Invite, read_only);
        let assign_available = self.can_picker(Picker::Assign, read_only);
        use crate::keyguide::ChatAction;
        let remove_files = self.can_target_draft(read_only);
        let primary = if self.can_cancel_upload(read_only, self.paint.upload_progress) {
            Some(Hit::CancelUpload)
        } else if self.supports(ChatAction::Retry, read_only) {
            Some(Hit::RetryPost)
        } else if self.supports(ChatAction::Attach, read_only) {
            Some(Hit::Attach)
        } else {
            None
        };
        let send = self
            .supports(ChatAction::Send, read_only)
            .then_some(Hit::Send);
        let paint = &mut self.paint;
        if let Some(active) = &mut self.active {
            active.history.visible_through = 0;
        }
        if outer.width == 0 || outer.height == 0 {
            return None;
        }
        let full = Rect {
            x: 0,
            y: 0,
            width: size.cols,
            height: size.rows,
        };
        let list_only = self.channel_chooser;
        if let Some(offset) = &mut self.members_scroll
            && let Some(active) = &self.active
            && let Some(summary) = self.catalog.get(&active.id)
        {
            let mut title = format!("Members · {}", channel_name(summary));
            if self.roles_enabled == Some(false) {
                title.push_str(" · Live updates unavailable");
            }
            paint_members(
                paint,
                theme,
                full,
                (list_background, true, invite_available),
                &title,
                active,
                offset,
            );
            return None;
        }
        let split = (!list_only && size.cols >= LIST_MIN_WIDTH)
            .then(|| {
                crate::tiling::partition_at(
                    full,
                    bkpr_protocol::Axis::Horizontal,
                    self.rail_width
                        .unwrap_or_else(|| (size.cols / 4).clamp(19, 24) - 1)
                        .clamp(12, size.cols.saturating_sub(24).max(12)),
                )
            })
            .flatten();
        let channels_wide = split.is_some();
        let (list, thread_column) = split
            .map_or((list_only.then_some(full), full), |(list, _, right)| {
                (Some(list), right)
            });
        let summary = self
            .active
            .as_ref()
            .and_then(|active| self.catalog.get(&active.id));
        let (list, member_rail) = match (list, summary) {
            (Some(rail), Some(channel))
                if !list_only
                    && rail.height >= 12
                    && Self::can_show_members(channel, self.roles_enabled) =>
            {
                let first = self
                    .channels_height
                    .unwrap_or(rail.height * 3 / 5)
                    .clamp(6, rail.height - 6);
                crate::tiling::partition_at(rail, bkpr_protocol::Axis::Vertical, first)
                    .map_or((Some(rail), None), |(channels, _, members)| {
                        (Some(channels), Some(members))
                    })
            }
            (rail, _) => (rail, None),
        };
        if let (Some(rail), Some(channel), Some(active)) =
            (member_rail, summary, self.active.as_ref())
        {
            let title = if self.roles_enabled == Some(false) {
                "Members · Snapshot".into()
            } else {
                format!("Members · {}", channel_name(channel))
            };
            paint.target(rail, Hit::MemberRail);
            paint_members(
                paint,
                theme,
                rail,
                (list_background, false, invite_available),
                &title,
                active,
                &mut self.rail_members_scroll,
            );
        }
        let writing = !read_only && summary.is_some_and(Self::can_write);
        let can_create = !read_only && self.catalog_ready && self.catalog_error.is_none();
        if let Some(outer) = list {
            let frame_body = paint.inlay(theme, outer, list_background, None);
            let body = rail_content(frame_body);
            paint.target(outer, Hit::List);
            let reserved = 1 + u16::from(!self.ids.is_empty());
            let has_settings =
                !read_only && summary.is_some_and(Self::can_manage) && body.height > reserved;
            let has_members = member_rail.is_none()
                && summary
                    .is_some_and(|channel| Self::can_show_members(channel, self.roles_enabled))
                && body.height > reserved + u16::from(has_settings);
            let has_create = can_create
                && body.height >= reserved + 2 + u16::from(has_settings) + u16::from(has_members);
            let actions =
                u16::from(has_settings) + u16::from(has_members) + 2 * u16::from(has_create);
            let first_channel = 1 + u16::from(
                !list_only && !self.ids.is_empty() && body.height > reserved + actions,
            );
            let list_height = body.height.saturating_sub(first_channel + actions);
            let (title, indent) = if list_only {
                ("Choose a channel", 0)
            } else {
                let title = "Channels";
                (
                    title,
                    body.width.saturating_sub(text_width(title) as u16) / 2,
                )
            };
            paint.card_line(
                theme,
                row(body.x + indent, body.y, body.width - indent),
                title,
                Role::Title,
                false,
                list_background,
            );
            let selected = self.active.as_ref().map(|active| &active.id);
            let offset = self
                .list_cursor
                .saturating_sub(list_height.saturating_sub(1) as usize);
            for (line, (index, id)) in self
                .ids
                .iter()
                .enumerate()
                .skip(offset)
                .take(list_height.into())
                .enumerate()
            {
                let summary = self.catalog.get(id);
                let unread = summary.is_some_and(|summary| summary.unread_attention);
                let open_questions = summary.map_or(0, questions::attention_count);
                let lead = if unread { "!" } else { " " };
                let name = channel_label(id, summary);
                let full = if open_questions == 0 {
                    format!("{lead}{name}")
                } else {
                    format!("{lead}?{open_questions} {name}")
                };
                let bounds = row(body.x, body.y + first_channel + line as u16, body.width);
                let chosen = list_only && self.list_cursor == index;
                let role = if unread || open_questions != 0 {
                    Role::Warning
                } else if selected == Some(id) {
                    Role::Accent
                } else {
                    Role::Base
                };
                if paint.hovered_channel.as_ref() == Some(id) {
                    paint.row_highlights[0] = Some(bounds);
                    let hover = crate::appearance::hover_background(theme, list_background);
                    paint.fill_card(theme, bounds, hover);
                    paint.card_line(theme, bounds, &full, role, false, hover);
                } else {
                    if chosen {
                        paint.row_highlights[1] = Some(bounds);
                    }
                    paint.card_line(theme, bounds, &full, role, chosen, list_background);
                }
                paint.target(
                    row(frame_body.x, bounds.y, frame_body.width),
                    Hit::Channel(index),
                );
            }
            if has_create {
                let visible = (self.ids.len().saturating_sub(offset)).min(usize::from(list_height));
                paint.target(
                    row(
                        body.x,
                        body.y + first_channel + visible as u16 + 1,
                        body.width,
                    ),
                    Hit::Create,
                );
            }
            if has_settings {
                paint.target(
                    row(body.x, body.y + body.height - 1, body.width),
                    Hit::Manage,
                );
            }
            if has_members {
                paint.target(
                    row(
                        body.x,
                        body.y + body.height - 1 - u16::from(has_settings),
                        body.width,
                    ),
                    Hit::Members,
                );
            }
        }
        if let Some((_, divider, _)) = split {
            paint.target(divider, Hit::Divider(bkpr_protocol::Axis::Horizontal));
        }
        if let Some(members) = member_rail {
            paint.target(
                row(members.x, members.y, members.width.saturating_sub(1)),
                Hit::Divider(bkpr_protocol::Axis::Vertical),
            );
        }
        if list_only {
            return None;
        }
        let left = thread_column.x;
        let columns = thread_column.width;
        let (Some(active), Some(summary)) = (&mut self.active, summary) else {
            let thread = paint.inlay(
                theme,
                Rect {
                    x: left,
                    y: 0,
                    width: columns,
                    height: size.rows,
                },
                list_background,
                None,
            );
            let reserve = if channels_wide {
                0
            } else {
                let (label, reserve) = narrow_channels_button(thread.width, 8);
                paint.channels_button(
                    theme,
                    row(thread.x, thread.y, text_width(label) as u16),
                    label,
                    Some(list_background),
                );
                reserve
            };
            if self
                .active
                .as_ref()
                .is_some_and(|active| active.id.0.is_empty())
                && self.catalog_ready
                && self.catalog_error.is_none()
            {
                let pending = assignment_pending;
                let label = match (self.roles_enabled, pending) {
                    (_, true) => "Assigning coordinator…",
                    (Some(true), false) => "No coordinator assigned",
                    (Some(false), false) => "Workspace roles unavailable",
                    (None, false) => "Checking workspace roles…",
                };
                let y = thread.y + thread.height.saturating_sub(1) / 2;
                let width = text_width(label).min(usize::from(thread.width)) as u16;
                paint.card_line(
                    theme,
                    row(thread.x + (thread.width - width) / 2, y, width),
                    label,
                    Role::Muted,
                    false,
                    list_background,
                );
                if assign_available && y + 1 < thread.y + thread.height {
                    let width = 30.min(thread.width);
                    let trigger = row(thread.x + (thread.width - width) / 2, y + 1, width);
                    paint.target(trigger, Hit::Assign);
                }
                return None;
            }
            let (label, role) = if let Some(error) = &self.catalog_error {
                (error.as_str(), Role::Error)
            } else if self.catalog_ready {
                ("No channels", Role::Muted)
            } else {
                ("Loading channels…", Role::Muted)
            };
            paint.card_line(
                theme,
                row(thread.x + reserve, thread.y, thread.width - reserve),
                label,
                role,
                false,
                list_background,
            );
            return None;
        };
        let draft = self.drafts.get(&active.id);
        let completion_roster = draft.map(|draft| {
            if draft.completing_role_target() {
                &self.candidates
            } else {
                &active.members
            }
        });
        let history = &mut active.history;
        let new = history.unread(summary);
        let status = thread_status(
            self.sends.get(&active.id),
            draft,
            history.error.as_deref(),
            new,
            history.behind(new),
            self.file_guard.is_some(),
            || {
                paint
                    .upload_progress
                    .expect("active upload sampled")
                    .label()
            },
        );
        let (catalog_rows, detail_rows) =
            status_rows(size.rows, self.catalog_error.is_some(), status.is_some());
        let status_rows = catalog_rows + detail_rows;
        let has_composer = writing && composer_fits(size.rows, status_rows);
        let atom_width = draft.map_or(0, Draft::attachment_wrap);
        let channels_in_composer = has_composer && (atom_width == 0 || columns != atom_width);
        let minimum_composer = atom_width + u16::from(!channels_wide && channels_in_composer);
        let preserves_caption = |width| columns < atom_width || width >= minimum_composer;
        let inset = u16::from(
            has_composer
                && columns >= 5
                && size.rows >= 6 + status_rows
                && preserves_caption(columns.saturating_sub(2)),
        );
        let history_inset = u16::from(
            columns >= 3 && size.rows >= 3.max(2 + status_rows) && (!has_composer || inset != 0),
        );
        let composer_columns = columns.saturating_sub(2 * inset);
        let composer_padding =
            u16::from(composer_columns >= 6 && preserves_caption(composer_columns - 1));
        let (button, button_width) = if channels_wide {
            ("", 0)
        } else if channels_in_composer {
            narrow_channels_button(composer_columns - composer_padding, 8.max(atom_width))
        } else {
            let thread_columns = Rect {
                width: columns.saturating_sub(2 * history_inset),
                ..thread_column
            }
            .inset_horizontal(crate::appearance::FANCY_PANE_PADDING * history_inset)
            .width;
            narrow_channels_button(thread_columns, 34)
        };
        let history_indent = if channels_in_composer {
            0
        } else {
            button_width
        };
        let composer_button_width = if channels_in_composer {
            button_width
        } else {
            0
        };
        let available_width =
            composer_columns.saturating_sub(composer_button_width + composer_padding);
        let available_rows = if has_composer {
            size.rows - 1 - status_rows - 2 * inset - history_inset
        } else {
            0
        };
        let file_count = draft.map_or(0, |draft| draft.files.len());
        let file_rows = (file_count as u16).min(available_rows.saturating_sub(1));
        let composer_draft = draft.filter(|_| has_composer);
        let max_composer_rows = if has_composer {
            let mut limit = MAX_COMPOSER_ROWS.min(available_rows - file_rows);
            if composer_draft.is_some_and(|draft| draft.completion.is_some()) {
                let needed = 2 + status_rows;
                let mut outer = 0;
                while outer <= size.rows {
                    let height = if inset != 0 {
                        crate::controller::content(Rect {
                            x: 0,
                            y: 0,
                            width: thread_column.width,
                            height: outer,
                        })
                        .height
                    } else {
                        outer
                    };
                    if height >= needed {
                        break;
                    }
                    outer += 1;
                }
                let room = size
                    .rows
                    .saturating_add(inset)
                    .saturating_sub(2 * inset + file_rows + outer);
                limit = limit.min(room.max(1));
            }
            limit
        } else {
            0
        };
        let mut items = [None; 2];
        if let Some(hit) = primary {
            items[0] = hit
                .button()
                .map(|(_, label)| (hit, Button::new(label).width()));
        }
        if let Some(hit) = send {
            items[1] = hit
                .button()
                .map(|(_, label)| (hit, Button::new(label).width()));
        }
        let reply = composer_draft.is_some_and(|draft| draft.reply_to.is_some());
        let primary_prompt = if reply {
            COMPOSER_REPLY_PROMPT
        } else {
            COMPOSER_PROMPT
        };
        let metrics = resolve_composer_layout(
            available_width,
            max_composer_rows,
            composer_draft,
            primary_prompt,
            items,
        );
        let ComposerMetrics {
            prompt,
            input_width,
            wrap_width,
            scrollbar,
            rows: composer_rows,
            min_rows,
            min_wrap,
            controls,
            text: composer_text,
            side_wrap,
        } = metrics;
        let fallback_layout = controls.iter().flatten().count() < items.iter().flatten().count()
            || prompt != primary_prompt;
        paint.composer_width = wrap_width;
        let composer_height = composer_rows + file_rows;
        let composer_at = size.rows - composer_height - 2 * inset;
        let (thread_outer, composer_outer) = if inset != 0 {
            let (thread, _, composer) = crate::tiling::partition_at(
                thread_column,
                bkpr_protocol::Axis::Vertical,
                composer_at,
            )
            .expect("representable composer split");
            (thread, composer)
        } else {
            (
                Rect {
                    height: composer_at,
                    ..thread_column
                },
                Rect {
                    y: composer_at,
                    height: composer_height,
                    ..thread_column
                },
            )
        };
        let thread = if history_inset != 0 {
            paint.inlay(theme, thread_outer, list_background, None);
            crate::controller::padded_content(thread_outer, crate::appearance::FANCY_PANE_PADDING)
        } else {
            paint.fill_card(theme, thread_outer, list_background);
            thread_outer
        };
        let completion_capacity = if has_composer
            && thread.width != 0
            && draft.is_some_and(|draft| draft.completion.is_some())
        {
            usize::from(thread.height.saturating_sub(1 + status_rows)).min(MAX_COMPLETIONS)
        } else {
            0
        };
        paint.mention_visible = completion_capacity != 0;
        let mut choices = [None; MAX_COMPLETIONS];
        if completion_capacity != 0
            && let Some(draft) = draft
            && let Some(roster) = completion_roster
        {
            for (slot, choice) in choices
                .iter_mut()
                .zip(draft.choices(roster.ready_entries(), completion_capacity))
            {
                *slot = Some(choice);
            }
        }
        let choice_count = choices.iter().flatten().count();
        paint.completion_capacity = choice_count;
        let completion_rows = choice_count.max(1).min(completion_capacity) as u16;
        let completion_at = thread.y + thread.height - completion_rows;
        let status_at = completion_at - status_rows;
        let history_width = thread.width - history_indent;
        let open_questions = questions::live_open_questions(summary)
            .filter(|_| status_at - thread.y > 1 && history_width != 0);
        let history_rect = Rect {
            x: thread.x + history_indent,
            y: thread.y,
            width: history_width,
            height: status_at - thread.y - u16::from(open_questions.is_some()),
        };
        if history_indent != 0 {
            paint.channels_button(
                theme,
                row(thread.x, thread.y, text_width(button) as u16),
                button,
                Some(list_background),
            );
        }
        let (_, gutter) = history_columns(history_rect.width);
        if gutter != 0 && !history.entries.is_empty() {
            let column = history_rect.x + gutter - 2;
            let mut style = card_style(theme, Role::Border, list_background);
            if let ColorSource::Rgb(fill) = list_background {
                style.foreground = crate::appearance::chat_divider_ink(fill);
                style.foreground_source = ColorSource::Rgb(style.foreground);
            }
            // Author headings with a model can span both sides of the divider.
            for y in history_rect.y..history_rect.y + history_rect.height {
                text(&mut paint.surface.frame, column, y, "│", false);
                style_cells(&mut paint.surface.frame, column, y, 1, &style);
            }
        }
        paint.history = history_rect;
        paint.images.begin_frame(history_rect.size(screen));
        paint.target(history_rect, Hit::History(None));
        let anchor = paint_history(
            paint,
            &mut history.entries,
            &active.members.entries,
            &mut self.images,
            &mut self.images_wanted,
            &active.id,
            history.anchor,
            theme,
            graphics,
            Some((&self.questions, writing)),
        );
        history.anchor = anchor;
        if anchor.is_some() && paint.initial_question_focus.is_some() && history.paused_at.is_none()
        {
            history.paused_at = Some(history.latest());
        }
        if let Some(open) = open_questions {
            let count = open.count;
            let mut label = questions::count_label(u64::from(count));
            if oldest_button(&label).width() > history_width {
                label = format!("{count} ?");
                if oldest_button(&label).width() > history_width {
                    label = count.to_string();
                }
            }
            let width = oldest_button(&label).width().min(history_width);
            paint.oldest = Some((
                questions::Target {
                    sequence: open.oldest_sequence,
                    id: open.oldest.clone(),
                },
                label,
            ));
            paint.target(
                row(thread.x + thread.width - width, status_at - 1, width),
                Hit::OldestQuestion,
            );
        }
        history.visible_through = paint.rendered.last().copied().unwrap_or(0);
        if history.entries.is_empty() && history.error.is_none() && history_rect.height != 0 {
            let label = if history.loaded {
                "No messages yet"
            } else {
                "Loading history…"
            };
            let width = text_width(label) as u16;
            let x = thread.x + thread.width.saturating_sub(width) / 2;
            let y =
                (thread.y + (thread.height - 1) / 2).min(history_rect.y + history_rect.height - 1);
            let x = if y == thread.y {
                x.max(history_rect.x)
            } else {
                x
            };
            paint.card_line(
                theme,
                row(x, y, thread.x + thread.width - x),
                label,
                Role::Muted,
                false,
                list_background,
            );
        }
        if let Some(error) = &self.catalog_error {
            paint.card_line(
                theme,
                row(history_rect.x, status_at, history_rect.width),
                &format!("Channel catalog stopped · {error}"),
                Role::Error,
                false,
                list_background,
            );
        }
        if detail_rows != 0
            && let Some((role, label, hit)) = status
        {
            let bounds = row(history_rect.x, status_at + catalog_rows, history_rect.width);
            if matches!(
                paint.upload_progress,
                Some(UploadProgress::Transferring { .. })
            ) {
                paint.upload_status = Some(bounds);
            }
            paint.card_line(theme, bounds, &label, role, false, list_background);
            if let Some(hit) = hit {
                paint.target(bounds, hit);
            }
        }
        if completion_rows > 0
            && let Some(draft) = draft
        {
            if choice_count == 0 {
                let roster = completion_roster.expect("completion roster");
                let label = if draft.completing_role_target() && self.roles_enabled != Some(true) {
                    "Workspace roles unavailable"
                } else if let Some((error, _)) = &roster.error {
                    error
                } else if roster.ready {
                    "No matching eligible agents · Esc cancels"
                } else {
                    "Loading eligible agents…"
                };
                paint.card_line(
                    theme,
                    row(thread.x, completion_at, thread.width),
                    label,
                    Role::Muted,
                    false,
                    list_background,
                );
            } else {
                for (i, (index, entry, chosen)) in choices.into_iter().flatten().enumerate() {
                    let bounds = row(thread.x, completion_at + i as u16, thread.width);
                    let (label, mut hint, role) = match entry {
                        crate::app::chat_draft::Choice::Slash(command) => {
                            (command.to_owned(), String::new(), Role::Accent)
                        }
                        crate::app::chat_draft::Choice::Coordinator(entry, _) => (
                            "@coordinator".into(),
                            format!(" · {}", safe_text(&entry.participant.display_name)),
                            Role::BrightAccent,
                        ),
                        crate::app::chat_draft::Choice::Agent(entry) => {
                            let (label, hint) = Draft::selection_label(entry, index);
                            (label, hint, sender_role(&entry.participant))
                        }
                    };
                    let label_width = text_width(&label).min(usize::from(bounds.width)) as u16;
                    if chosen
                        && let Some(scope) =
                            draft.completion_wake_preview(summary.settings.user_wake)
                        && usize::from(label_width) + text_width(&hint) + text_width(scope) + 3
                            <= usize::from(bounds.width)
                    {
                        hint.push_str(" · ");
                        hint.push_str(scope);
                    }
                    let background = if chosen {
                        paint.row_highlights[1] = Some(bounds);
                        let background = theme.background(Role::Selected, false);
                        paint.fill_card(theme, bounds, background);
                        background
                    } else {
                        list_background
                    };
                    let mut style = card_style(theme, role, background);
                    style.bold |= chosen;
                    paint.styled_line(row(bounds.x, bounds.y, label_width), &label, &style, false);
                    paint.card_line(
                        theme,
                        row(bounds.x + label_width, bounds.y, bounds.width - label_width),
                        &hint,
                        Role::Muted,
                        false,
                        background,
                    );
                    paint.target(bounds, Hit::Mention(index));
                }
            }
        }
        if composer_rows > 0 {
            let outer = composer_outer;
            let body = if inset != 0 {
                paint.inlay(theme, outer, composer_background, Some(6))
            } else {
                paint.fill_card(theme, outer, composer_background);
                outer
            };
            let area = Rect {
                x: body.x + composer_button_width + composer_padding,
                width: body.width - composer_button_width - composer_padding,
                ..body
            };
            let composer = ComposerPaint {
                area,
                input: Rect {
                    width: input_width,
                    height: composer_rows,
                    ..area
                },
                rows: composer_rows,
                max_rows: max_composer_rows,
                min_rows,
                min_wrap,
                prompt,
                scrollbar,
                side_wrap,
                layout_width: available_width,
                primary_prompt,
                items,
                controls,
                fallback_layout,
                focused: focused
                    && self.questions.focus.is_none()
                    && !self.sends.contains_key(&active.id),
                stable_thread: !draft_affects_thread(draft),
            };
            paint.composer = Some(composer);
            paint.target(composer.area, Hit::Composer);
            if composer_button_width > 0 {
                paint.channels_button(
                    theme,
                    row(body.x, body.y, text_width(button) as u16),
                    button,
                    Some(composer_background),
                );
            }
            for control in controls.iter().flatten() {
                paint.target(
                    row(area.x + control.x, area.y + control.row, control.width),
                    control.hit,
                );
            }
            if let Some(draft) = draft.filter(|_| file_rows > 0) {
                let rows = usize::from(file_rows);
                let first = first_file_row(file_count, rows, self.file_cursor);
                let button_width = Button::new(REMOVE_FILE).width();
                for (i, attachment) in draft.files.iter().skip(first).take(rows).enumerate() {
                    let file = &attachment.file;
                    let index = first + i;
                    let bounds = row(area.x, area.y + composer_rows + i as u16, area.width);
                    let label_area = if remove_files && bounds.width >= button_width + 5 {
                        let width = bounds.width - button_width;
                        paint.target(
                            row(bounds.x + width, bounds.y, button_width),
                            Hit::RemoveFile(index),
                        );
                        Rect {
                            width: width - 1,
                            ..bounds
                        }
                    } else {
                        bounds
                    };
                    let meta = format!("{}/{} · {} B", index + 1, file_count, file.size());
                    let meta_width = text_width(&meta) as u16;
                    let selected = self.file_cursor == Some(index);
                    let mut name_area = label_area;
                    if label_area.width >= meta_width + 5 {
                        name_area.width -= meta_width + 1;
                        paint.card_line(
                            theme,
                            row(label_area.x + name_area.width + 1, label_area.y, meta_width),
                            &meta,
                            Role::Muted,
                            selected,
                            composer_background,
                        );
                    }
                    paint.card_line(
                        theme,
                        name_area,
                        &safe_text(file.name()),
                        if file.needs_reselection() {
                            Role::Error
                        } else {
                            Role::Info
                        },
                        selected,
                        composer_background,
                    );
                }
            }
            Some(composer_text)
        } else {
            None
        }
    }
}

/// The line above the composer: sending, drafting and history state.
fn thread_status<'a>(
    send: Option<&Send>,
    draft: Option<&'a Draft>,
    error: Option<&'a str>,
    new: u64,
    reading: bool,
    file_action: bool,
    upload: impl FnOnce() -> Cow<'static, str>,
) -> Option<(Role, Cow<'a, str>, Option<Hit>)> {
    if let Some(send) = send {
        let (role, label) = match send {
            Send::Pending { .. } => (Role::Info, Cow::Borrowed("Sending…")),
            Send::Uploading(_) => (Role::Info, upload()),
            Send::SettingRole => (Role::Info, Cow::Borrowed("Updating Coordinator…")),
            Send::Unknown(_) => (
                Role::Error,
                Cow::Borrowed("Send outcome unknown · Ctrl-r retries the same post"),
            ),
        };
        Some((role, label, None))
    } else if draft.is_some_and(|draft| draft.staging.is_some()) {
        Some((Role::Info, Cow::Borrowed("Preparing attachments…"), None))
    } else if let Some(error) =
        draft.and_then(|draft| draft.error.as_deref().or(draft.input.error()))
    {
        Some((Role::Error, Cow::Borrowed(error), None))
    } else if let Some(error) = error {
        Some((Role::Error, Cow::Borrowed(error), None))
    } else if reading {
        Some((
            Role::Info,
            if new > 0 {
                Cow::Owned(format!("{new} new · [Latest]"))
            } else {
                Cow::Borrowed("Reading history · [Latest]")
            },
            Some(Hit::Latest),
        ))
    } else if file_action {
        Some((Role::Info, Cow::Borrowed("Working on attachment…"), None))
    } else {
        None
    }
}

/// Rows taken by the catalog error and the thread status at this height.
fn status_rows(rows: u16, catalog_error: bool, status: bool) -> (u16, u16) {
    let catalog = u16::from(catalog_error);
    (catalog, u16::from(status && rows > 1 + catalog))
}

fn composer_fits(rows: u16, status_rows: u16) -> bool {
    rows > 1 + status_rows
}

fn picker_status_label(picker: Picker, active: &Active, candidates: &Roster) -> &'static str {
    if picker.failed(active, candidates) {
        "Retry · Load failed"
    } else if picker.choices(active, candidates).is_some() {
        "No eligible agents"
    } else {
        "Loading agents…"
    }
}

fn rail_content(body: Rect) -> Rect {
    body.inset_horizontal(u16::from(body.width >= 3))
}

fn paint_members(
    paint: &mut Paint,
    theme: &Theme,
    outer: Rect,
    (background, show_back, invite): (ColorSource, bool, bool),
    title: &str,
    active: &Active,
    offset: &mut usize,
) {
    let body = rail_content(paint.inlay(theme, outer, background, None));
    if body.width == 0 || body.height == 0 {
        return;
    }
    let back_width = Button::new(MEMBER_BACK).width();
    let back = if show_back && body.width >= back_width + 8 {
        paint.target(
            row(body.x + body.width - back_width, body.y, back_width),
            Hit::MemberBack,
        );
        back_width + 1
    } else {
        0
    };
    paint.card_line(
        theme,
        row(body.x, body.y, body.width - back),
        title,
        Role::Title,
        false,
        background,
    );
    let invite = invite && body.height >= 3;
    if invite {
        paint.target(
            row(body.x, body.y + body.height - 1, body.width),
            Hit::Invite,
        );
    }
    let rows = usize::from(body.height - 1 - u16::from(invite));
    if rows == 0 {
        return;
    }
    paint.member_page_rows = rows;
    let members = active.members.ready_entries();
    let status = if let Some((error, _)) = &active.members.error {
        Some((error.as_str(), Role::Error))
    } else if !active.members.ready {
        Some(("Loading members…", Role::Muted))
    } else if members.is_empty() {
        Some(("No members", Role::Muted))
    } else {
        None
    };
    if let Some((status, role)) = status {
        paint.card_line(
            theme,
            row(body.x, body.y + 1, body.width),
            status,
            role,
            false,
            background,
        );
        return;
    }
    let mut remaining = members;
    let groups = MemberGroup::ALL.map(|group| {
        let end = remaining.partition_point(|entry| member_group(entry) == group);
        let (entries, rest) = remaining.split_at(end);
        remaining = rest;
        (group, entries)
    });
    let headings = groups
        .iter()
        .filter(|(_, entries)| !entries.is_empty())
        .count();
    paint.members_max_scroll = (members.len() + headings).saturating_sub(rows);
    *offset = (*offset).min(paint.members_max_scroll);
    let mut y = body.y + 1;
    let mut skip = *offset;
    let end = body.y + body.height - u16::from(invite);
    for (group, entries) in groups
        .into_iter()
        .filter(|(_, entries)| !entries.is_empty())
    {
        if skip == 0 {
            paint.card_line(
                theme,
                row(body.x, y, body.width),
                group.label(),
                Role::Title,
                false,
                background,
            );
            y += 1;
        } else {
            skip -= 1;
        }
        for entry in entries.iter().skip(skip).take(usize::from(end - y)) {
            let indent = u16::from(body.width > 1);
            let width = body.width - indent;
            let mut label = safe_text(&entry.participant.display_name);
            if entry.model.is_some()
                && let Some(model) = ModelCaption::beside(
                    entry.model.as_deref(),
                    width,
                    text_width(&label) as u16,
                    4,
                )
            {
                let name = window::FittedCaption::fit(&label, width - model.width_with_separator());
                let mut fitted = String::new();
                name.push_to(&mut fitted);
                model.push_after(&mut fitted);
                label = fitted;
            }
            paint.card_line(
                theme,
                row(body.x + indent, y, width),
                &label,
                sender_role(&entry.participant),
                false,
                background,
            );
            y += 1;
        }
        if y == end {
            break;
        }
        skip = skip.saturating_sub(entries.len());
    }
}

fn first_file_row(count: usize, rows: usize, selected: Option<usize>) -> usize {
    selected
        .map_or(0, |index| index.saturating_add(1).saturating_sub(rows))
        .min(count.saturating_sub(rows))
}

fn resolve_composer_layout(
    available_width: u16,
    max_composer_rows: u16,
    composer_draft: Option<&Draft>,
    primary_prompt: &'static str,
    items: [Option<(Hit, u16)>; 2],
) -> ComposerMetrics {
    let resolve = |prompt: &'static str| -> Option<ComposerMetrics> {
        if items[0].is_some() && items[1].is_some() {
            if max_composer_rows >= 2 {
                let side_wrap =
                    composer_input_width(available_width, max_composer_rows, prompt, items, false)
                        .map(|(_, _, wrap)| wrap);
                if let Some(side_wrap) = side_wrap
                    && composer_draft.is_none_or(|draft| draft.fits_one_line(side_wrap))
                    && let Some(side) = attempt_composer_layout(
                        available_width,
                        max_composer_rows,
                        composer_draft,
                        prompt,
                        items,
                        false,
                    )
                {
                    return Some(side);
                }
                if let Some(mut stacked) = attempt_composer_layout(
                    available_width,
                    max_composer_rows,
                    composer_draft,
                    prompt,
                    items,
                    true,
                ) {
                    stacked.side_wrap = side_wrap;
                    return Some(stacked);
                }
                if let Some(side) = attempt_composer_layout(
                    available_width,
                    max_composer_rows,
                    composer_draft,
                    prompt,
                    items,
                    false,
                ) {
                    return Some(side);
                }
            } else if let Some(side) = attempt_composer_layout(
                available_width,
                max_composer_rows,
                composer_draft,
                prompt,
                items,
                false,
            ) {
                return Some(side);
            }
            for single in [[items[0], None], [None, items[1]]] {
                if let Some(one) = attempt_composer_layout(
                    available_width,
                    max_composer_rows,
                    composer_draft,
                    prompt,
                    single,
                    false,
                ) {
                    return Some(one);
                }
            }
        } else if let Some(one) = attempt_composer_layout(
            available_width,
            max_composer_rows,
            composer_draft,
            prompt,
            items,
            false,
        ) {
            return Some(one);
        }
        None
    };
    resolve(primary_prompt)
        .or_else(|| {
            (primary_prompt != COMPOSER_FALLBACK_PROMPT)
                .then(|| resolve(COMPOSER_FALLBACK_PROMPT))
                .flatten()
        })
        .or_else(|| {
            composer_draft
                .filter(|draft| !draft.files.is_empty())
                .and_then(|_| resolve(""))
        })
        .or_else(|| {
            attempt_composer_layout(
                available_width,
                max_composer_rows,
                composer_draft,
                primary_prompt,
                [None, None],
                false,
            )
        })
        .or_else(|| {
            attempt_composer_layout(
                available_width,
                max_composer_rows,
                composer_draft,
                COMPOSER_FALLBACK_PROMPT,
                [None, None],
                false,
            )
        })
        .or_else(|| {
            attempt_composer_layout(
                available_width,
                max_composer_rows,
                composer_draft,
                "",
                [None, None],
                false,
            )
        })
        .unwrap_or_else(|| {
            // At the minimum width the text gets every available cell, including
            // the usual trailing caret position. Only here can a caption abbreviate.
            let wrap_width = available_width.max(1);
            let text = ComposerText::new(composer_draft, wrap_width);
            ComposerMetrics {
                prompt: "",
                input_width: available_width,
                wrap_width,
                scrollbar: false,
                rows: text.rows(max_composer_rows),
                min_rows: 1,
                min_wrap: 1,
                controls: [None; 2],
                text,
                side_wrap: None,
            }
        })
}

fn paint_composer(
    paint: &mut Paint,
    theme: &Theme,
    background: ColorSource,
    composer: ComposerPaint,
    draft: Option<&Draft>,
    draft_text: &ComposerText,
) {
    let Rect {
        x: left,
        y: top,
        width: columns,
        ..
    } = composer.input;
    let caret = draft_text.caret;
    let visible_from = draft.map_or(0, |draft| {
        draft.scroll_offset(
            draft_text.lines.len().max(1),
            caret,
            usize::from(composer.rows).max(1),
        )
    });
    let prompt = composer.prompt;
    let prompt_width = text_width(prompt).min(usize::from(columns)) as u16;
    paint.card_line(
        theme,
        row(left, top, prompt_width),
        prompt,
        Role::Accent,
        false,
        background,
    );
    let scrollbar = u16::from(composer.scrollbar);
    let text_left = left.saturating_add(prompt_columns(prompt));
    let text_columns = columns.saturating_sub(prompt_columns(prompt) + scrollbar);
    let wrap_width = usize::from(paint.composer_width);
    if composer.scrollbar && columns > 0 {
        let total = draft_text.lines.len().max(1);
        let visible = usize::from(composer.rows);
        if let Some(thumb) =
            bkpr_tui_framework::scrollbar_thumb(composer.rows, total, visible, visible_from)
        {
            let track = left + columns - 1;
            let thumb_style = card_style(theme, Role::Base, background);
            let track_style = card_style(theme, Role::Muted, background);
            for index in 0..composer.rows {
                let (glyph, style) = if thumb.contains(&index) {
                    ("┃", &thumb_style)
                } else {
                    ("│", &track_style)
                };
                let y = top + index;
                text(&mut paint.surface.frame, track, y, glyph, false);
                style_cells(&mut paint.surface.frame, track, y, 1, style);
            }
        }
    }
    let mut reference_count = 0;
    if let Some(draft) = draft {
        let base_style = card_style(theme, Role::Base, background);
        let mention_style = card_style(theme, Role::Secondary, background);
        for (i, line) in draft_text
            .lines
            .iter()
            .enumerate()
            .skip(visible_from)
            .take(composer.rows.into())
        {
            let y = top + (i - visible_from) as u16;
            let bounds = row(text_left, y, text_columns);
            if draft.files.is_empty() {
                paint.styled_line(bounds, &draft.input.value[line.clone()], &base_style, false);
            } else {
                let mut x = text_left;
                let right = text_left + text_columns;
                for (range, slot) in draft.display_runs(line.clone()) {
                    let value = slot.map_or_else(
                        || &draft.input.value[range],
                        |slot| draft.reference_label(slot, wrap_width),
                    );
                    let cells = text_width(value) as u16;
                    let width = cells.min(right - x);
                    if let Some(slot) = slot {
                        if width < cells {
                            break;
                        }
                        let rect = row(x, y, width);
                        let file = &draft.files[slot];
                        let kind = file.file.attachment_kind();
                        if value.starts_with('[') {
                            let key = DraftReferenceKey {
                                id: file.id,
                                rect,
                                slot,
                                kind,
                            };
                            let references = &mut paint.draft_references;
                            if let Some(reference) = references.get_mut(reference_count) {
                                if reference.key != key {
                                    *reference = DraftReferencePaint::new(key);
                                    paint.controls_key = None;
                                }
                            } else {
                                references.push(DraftReferencePaint::new(key));
                                paint.controls_key = None;
                            }
                            references[reference_count].paint(
                                &mut paint.surface.frame,
                                theme,
                                draft,
                                value,
                            );
                            reference_count += 1;
                        } else {
                            let role = match kind {
                                AttachmentKind::Image => Role::Accent,
                                AttachmentKind::File => Role::Info,
                            };
                            paint.card_line(theme, rect, value, role, false, background);
                        }
                    } else {
                        paint.styled_line(row(x, y, width), value, &base_style, false);
                    }
                    x += width;
                }
            }
            for span in draft.highlighted(line) {
                let x = bounds.x
                    + (draft.display_width(line.start..span.start, wrap_width) as u16)
                        .min(bounds.width);
                let width = (text_width(&draft.input.value[span]) as u16)
                    .min(bounds.x.saturating_add(bounds.width).saturating_sub(x));
                style_cells(&mut paint.surface.frame, x, y, width, &mention_style);
            }
        }
    }
    if reference_count < paint.draft_references.len() {
        paint.draft_references.truncate(reference_count);
        paint.controls_key = None;
    }
    let caret_row = caret.saturating_sub(visible_from);
    if composer.focused && text_columns > 0 && caret_row < usize::from(composer.rows) {
        let col = draft
            .and_then(|draft| {
                draft_text
                    .lines
                    .get(caret)
                    .map(|line| draft.display_width(line.start..draft.input.cursor, wrap_width))
            })
            .unwrap_or(0);
        let y = top + caret_row as u16;
        let mut x = text_left + col.min(usize::from(text_columns - 1)) as u16;
        // The narrow fallback can use the trailing caret cell for content.
        // On a full row, place the caret on the last glyph's anchor, not its tail.
        let cells = &paint.surface.frame.rows[usize::from(y)].cells;
        while x > text_left && cells[usize::from(x)].width == 0 {
            x -= 1;
        }
        paint.surface.frame.cursor = Cursor {
            x,
            y,
            visible: true,
            blinking: false,
            shape: CursorShape::Bar,
            color: None,
        };
    }
}

fn oldest_button(label: &str) -> Button<'_> {
    Button::icon_caption("↑", label)
}

#[derive(Clone, Copy)]
struct QuestionReveal {
    sequence: u64,
    // None jumps to the top of the form; a focused control scrolls only as needed.
    control: Option<questions::Control>,
}

fn paint_question_forms(
    paint: &mut Paint,
    theme: &Theme,
    active: &Active,
    questions: &questions::State,
    focus: Option<QuestionFocus>,
    mut place: impl FnMut(Rect, ButtonState, FormFace) -> bool,
) {
    let Some(key) = paint.key else {
        return;
    };
    if paint.questions.is_empty() {
        return;
    }
    let idle = form::Interaction::default();
    let frame = &mut paint.surface.frame;
    if matches!(focus, Some(QuestionFocus::Form(_))) {
        frame.cursor.visible = false;
    }
    let background = card_style(theme, Role::Base, key.backgrounds[0]);
    for &QuestionPaint {
        sequence,
        entry,
        view,
        key,
    } in &paint.questions
    {
        let entry = &active.history.entries[entry];
        let form = entry
            .message
            .question_form
            .as_ref()
            .expect("visible question");
        let draft = questions.draft(&active.id, &entry.message.message.id);
        let interaction = if focus == Some(QuestionFocus::Form(sequence)) && key.writable {
            &questions.interaction
        } else {
            &idle
        };
        clear(frame, view.area);
        for y in view.area.y..view.area.y + view.area.height {
            style_cells(frame, view.area.x, y, view.area.width, &background);
        }
        let cursor = questions::with_layout(form, draft, view.area.width, key.writable, |layout| {
            layout.paint(frame, view, theme, interaction, &mut place)
        });
        if let Some(cursor) = cursor {
            frame.cursor = cursor;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_history(
    paint: &mut Paint,
    entries: &mut VecDeque<Entry>,
    members: &[ChannelRosterEntry],
    images: &mut chat_images::Cache,
    wanted: &mut Vec<chat_images::ImageWant>,
    channel: &ChannelId,
    mut anchor: Option<Anchor>,
    theme: &Theme,
    graphics: bool,
    questions: Option<(&questions::State, bool)>,
) -> Option<Anchor> {
    let area = paint.history;
    if area.width == 0 || area.height == 0 {
        return anchor;
    }
    let background = paint.surface.frame.rows[usize::from(area.y)].cells[usize::from(area.x)]
        .style
        .background_source;
    paint.widget.select(channel);
    let (body, nick) = history_body(area);
    let compact = nick == 0;
    let width = body.width;
    let cells = (paint.images.size.cell_width, paint.images.size.cell_height);
    // Both only grow, so the sum changes whenever either does.
    let revision = images.inline_revision() + paint.widget.revision();
    let mut total = 0;
    let mut duplicates = HashMap::<&str, Option<&ParticipantId>>::new();
    let entry_count = entries.len();
    let pending = paint.pending_question_reveal.take();
    let mut reveal_row = None;
    for (index, entry) in entries.iter_mut().enumerate() {
        let sequence = entry.sequence();
        let prefix = entry.history_prefix(compact);
        let old_prefix = entry.history_prefix.replace(prefix);
        let old_text_rows = entry.text_rows();
        let old_question_rows = entry.question_rows();
        let target = anchor
            .filter(|anchor| anchor.sequence == sequence)
            .and_then(|anchor| {
                let local = anchor.line.checked_sub(old_prefix?)?;
                (local < entry.layout.len()).then(|| layout_anchor_target(&entry.layout, local))
            });
        entry.wrap(
            (width, graphics, cells),
            (revision, inline_widget::has_room(area.height)),
            |id| images.inline_dimensions(channel, id),
            |image| {
                paint
                    .widget
                    .rows(inline_widget::Key { sequence, image }, area.height)
            },
        );
        let question_offset = prefix + entry.text_rows();
        let mut jumped = false;
        if entry.message.question_form.is_some() {
            let (draft, writable) = questions.map_or((None, false), |(state, writable)| {
                (state.draft(channel, &entry.message.message.id), writable)
            });
            let reveal = pending.filter(|pending| pending.sequence == sequence);
            let destination = entry.measure_question(width, draft, writable, reveal);
            if let Some(reveal) = reveal {
                paint.initial_question_focus =
                    destination.and_then(|(control, _)| control.map(|control| (sequence, control)));
                if reveal.control.is_none() {
                    let viewport = usize::from(area.height);
                    let line = match destination {
                        Some((_, row)) if question_offset + row < viewport => 0,
                        Some((Some(_), row)) => {
                            question_offset + (row + 1).saturating_sub(viewport)
                        }
                        Some((None, row)) => question_offset + row,
                        None => question_offset,
                    };
                    anchor = Some(Anchor { sequence, line });
                    jumped = true;
                } else if let Some((_, row)) = destination {
                    reveal_row = Some(total + question_offset + row);
                }
            }
        }
        let question_rows = entry.question_rows();
        let len = question_offset
            + question_rows
            + entry.file_rows()
            + usize::from(index + 1 < entry_count);
        if !jumped
            && let Some(held) = anchor.as_mut().filter(|anchor| anchor.sequence == sequence)
            && let Some(old_prefix) = old_prefix
        {
            let old_question = old_prefix + old_text_rows;
            held.line = (if let Some(target) = target {
                prefix + resolve_layout_anchor(&entry.layout, target, held.line - old_prefix)
            } else if held.line < old_prefix {
                held.line.min(prefix.saturating_sub(1))
            } else if held.line < old_question {
                prefix + (held.line - old_prefix).min(entry.text_rows().saturating_sub(1))
            } else if held.line < old_question + old_question_rows {
                question_offset + (held.line - old_question).min(question_rows.saturating_sub(1))
            } else {
                question_offset + question_rows + held.line - old_question - old_question_rows
            })
            .min(len.saturating_sub(1));
        }
        paint.ranges.push(Range {
            sequence,
            start: total,
            len,
            question: (question_rows != 0).then_some((question_offset, question_rows)),
        });
        total += len;
    }
    for entry in entries.iter() {
        let author = &entry.message.message.author;
        duplicates
            .entry(&author.display_name)
            .and_modify(|known| {
                if *known != Some(&author.id) {
                    *known = None;
                }
            })
            .or_insert(Some(&author.id));
    }
    paint.tail = total.saturating_sub(area.height as usize);
    let mut start = anchor
        .and_then(|anchor| {
            paint
                .ranges
                .iter()
                .find(|range| range.sequence == anchor.sequence)
                .map(|range| range.start + anchor.line.min(range.len.saturating_sub(1)))
        })
        .unwrap_or(paint.tail)
        .min(paint.tail);
    if let Some(row) = reveal_row {
        let reveal = start
            .min(row)
            .max((row + 1).saturating_sub(usize::from(area.height)))
            .min(paint.tail);
        if reveal != start {
            start = reveal;
            anchor = paint.anchor_at(start);
        }
    }
    paint.start = start;
    let end = start + area.height as usize;
    let first = paint
        .ranges
        .partition_point(|range| range.start + range.len <= start);
    for (index, entry) in entries.iter().enumerate().skip(first) {
        let Range {
            sequence,
            start: at,
            len,
            question,
        } = paint.ranges[index];
        if at >= end {
            break;
        }
        let upper = start.max(at);
        let message_end = at + len - usize::from(index + 1 < entry_count);
        let lower = end.min(message_end);
        if upper >= lower {
            continue;
        }
        paint.target(
            Rect {
                x: area.x,
                y: area.y + (upper - start) as u16,
                width: area.width,
                height: (lower - upper) as u16,
            },
            Hit::History(Some(index)),
        );
        let meta = &entry.message.message;
        let header = entry.has_header(compact);
        let x = body.x;
        if upper == at {
            let y = area.y + (at - start) as u16;
            let minute = (meta.posted_at_ms / 60_000) % 1_440;
            let time = format!("{:02}:{:02}", minute / 60, minute % 60);
            paint.card_line(
                theme,
                row(area.x, y, area.width.min(5)),
                &time,
                Role::Muted,
                false,
                background,
            );
            let label = history_author_label(
                entry,
                duplicates.get(meta.author.display_name.as_str()) == Some(&None),
                if header {
                    area.width.saturating_sub(6)
                } else {
                    nick
                },
            );
            let aligned = if header {
                0
            } else {
                nick - text_width(&label) as u16
            };
            markdown::paint_run(
                &mut paint.surface.frame,
                theme,
                area.x + 6 + aligned,
                y,
                markdown::Run {
                    text: &label,
                    style: markdown::Style {
                        bold: meta.author.kind == ParticipantKind::User,
                        ..markdown::Style::default()
                    },
                    source: None,
                    hyperlink: None,
                },
                Some(sender_role(&meta.author)),
            );
        }
        let relative =
            |line: usize| (line >= upper && line < lower).then(|| area.y + (line - start) as u16);
        let mut line = at + usize::from(header);
        if let Some(attribution) = &meta.role {
            if let Some(y) = relative(line) {
                let label = format!("Posted as {}", roles_ui::label(attribution.role));
                paint.card_line(
                    theme,
                    row(x, y, width),
                    &label,
                    Role::BrightAccent,
                    false,
                    background,
                );
            }
            line += 1;
        }
        if meta.intent != PostIntent::Note {
            let (label, role) = if meta.intent == PostIntent::Question {
                ("? Question", Role::Warning)
            } else {
                ("◆ Report", Role::Success)
            };
            if let Some(y) = relative(line) {
                paint.card_line(theme, row(x, y, width), label, role, false, background);
            }
            line += 1;
        }
        if entry.shows_reply()
            && let Some(reply) = &meta.reply_to
        {
            if let Some(y) = relative(line) {
                let author = entries
                    .iter()
                    .find(|source| source.message.message.id == *reply)
                    .map(|source| source.message.message.author.display_name.as_str());
                let label = match author {
                    Some(author) => format!("↪ Reply to {}", safe_text(author)),
                    None => format!("↪ Reply to {}", safe_text(reply.as_ref())),
                };
                paint.card_line(
                    theme,
                    row(x, y, width),
                    &label,
                    Role::Info,
                    false,
                    background,
                );
            }
            line += 1;
        }
        if !meta.mentions.is_empty() {
            if let Some(y) = relative(line) {
                let mut label = String::from("@ Addressed: ");
                for (n, id) in meta.mentions.iter().enumerate() {
                    if n != 0 {
                        label.push_str(", ");
                    }
                    if let Some(coordinator) =
                        meta.coordinator_addressee.as_ref().filter(|p| p.id == *id)
                    {
                        label.push_str("@coordinator (");
                        label.push_str(&safe_text(&coordinator.display_name));
                        label.push(')');
                    } else {
                        let name = mention_name(id, members, entries);
                        paint.unnamed_mention |= name.is_none();
                        label.push_str(&safe_text(name.unwrap_or(id.as_ref())));
                    }
                    if text_width(&label) > usize::from(width) {
                        break;
                    }
                }
                paint.card_line(
                    theme,
                    row(x, y, width),
                    &label,
                    Role::Secondary,
                    false,
                    background,
                );
            }
            line += 1;
        }
        if let Some(link) = &entry.answer_link {
            if let Some(y) = relative(line) {
                let rect = row(x, y, Button::new(link.caption()).width().min(width));
                paint.target(rect, Hit::QuestionAnswer(sequence));
            }
            line += 1;
        }
        let first = upper.saturating_sub(line);
        let last = lower.saturating_sub(line).min(entry.layout.len());
        for offset in first..last {
            let Some(y) = relative(line + offset) else {
                continue;
            };
            let wrapped = entry
                .document
                .row(&entry.layout, offset)
                .expect("visible row");
            let prefix = wrapped.continuation_prefix as u16;
            let copyable = !wrapped.code_header;
            let text_x = wrapped
                .paint_background(&mut paint.surface.frame, theme, row(x, y, width))
                .x;
            let mut col = text_x;
            for run in wrapped.runs() {
                if let Some(slot) = run.source.as_ref().and_then(|source| {
                    let span = entry.message.attachment_spans.iter().find(|span| {
                        source.start == span.start as usize && source.end == span.end as usize
                    })?;
                    entry
                        .message
                        .attachments
                        .iter()
                        .position(|file| file.id == span.attachment_id)
                }) {
                    let rect = row(col, y, text_width(run.text) as u16);
                    col += rect.width;
                    let key = CardKey { sequence, slot };
                    paint.references.push(ReferencePaint {
                        rect,
                        key,
                        entry: index,
                        presentation: None,
                    });
                    paint.cards.add_reference(key);
                    paint.target(rect, Hit::FileReference(key));
                    continue;
                }
                let style = run.style;
                let hyperlink = run.hyperlink;
                mention_runs(run, &meta.mention_spans, |value, mention_role| {
                    col += markdown::paint_run(
                        &mut paint.surface.frame,
                        theme,
                        col,
                        y,
                        markdown::Run {
                            text: value,
                            style,
                            source: None,
                            hyperlink,
                        },
                        mention_role,
                    );
                });
            }
            if copyable {
                paint.rows.push(HistoryRow {
                    sequence,
                    offset,
                    y,
                    x: text_x,
                    prefix,
                    end: col,
                });
            }
        }
        for block in entry.layout.illustrations() {
            let image_line = line + block.rows.start;
            if image_line >= end || line + block.rows.end <= start {
                continue;
            }
            let slot = entry.inline_files[block.image].expect("resolved inline attachment");
            let file = &entry.message.attachments[slot];
            let origin = image_line as i32 - start as i32;
            if inline_widget::is_widget(file) {
                let key = inline_widget::Key {
                    sequence,
                    image: block.image,
                };
                let alt = &entry.document.images()[block.image].alt_text;
                let alt = alt
                    .strip_prefix("[image: ")
                    .and_then(|alt| alt.strip_suffix(']'))
                    .unwrap_or(alt);
                let slot = (
                    x + block.columns.start,
                    origin,
                    block.columns.end - block.columns.start,
                );
                paint.widget_slot(theme, key, file, alt, slot, graphics, background);
                continue;
            }
            let mounted = if graphics {
                chat_images::want(wanted, &file.id, chat_images::ImageRequest::inline(file));
                images
                    .inline_visible(channel, &file.id)
                    .is_some_and(|image| {
                        let frame = paint.images.frame_for(image);
                        block.mount(frame, image, (i32::from(x - area.x), origin))
                    })
            } else {
                false
            };
            if !mounted {
                block.placeholder(
                    &mut paint.surface.frame,
                    theme,
                    (x, i32::from(area.y) + origin),
                    area,
                    &entry.document.images()[block.image].alt_text,
                );
            }
        }
        line += entry.text_rows();
        if let Some((offset, height)) = question {
            let form_start = at + offset;
            let first = upper.max(form_start);
            let last = lower.min(form_start + height);
            if first < last {
                let view = form::Viewport {
                    area: Rect {
                        x,
                        y: area.y + (first - start) as u16,
                        width,
                        height: (last - first) as u16,
                    },
                    first_row: first - form_start,
                };
                paint.questions.push(QuestionPaint {
                    sequence,
                    entry: index,
                    view,
                    key: entry.question_metrics.expect("laid out question").key,
                });
                paint.target(view.area, Hit::QuestionForm(sequence));
            }
            line += height;
        }
        for (slot, bounds) in entry.file_grid.iter().enumerate() {
            let item_line = line + usize::from(bounds.y);
            if item_line >= end {
                break;
            }
            if item_line + usize::from(bounds.height) > start {
                cards::paint_content(
                    paint,
                    images,
                    wanted,
                    channel,
                    &entry.message.attachments[slot],
                    &entry.files[slot],
                    CardKey { sequence, slot },
                    tile::Dimensions {
                        width: bounds.width,
                        height: bounds.height,
                    },
                    x + bounds.x,
                    i32::from(area.y) + item_line as i32 - start as i32,
                    theme,
                    graphics,
                );
            }
        }
        if lower == message_end {
            paint.rendered.push(sequence);
        }
    }
    anchor
}

fn history_author_label(entry: &Entry, duplicate: bool, width: u16) -> String {
    if width == 0 {
        return String::new();
    }
    let author = &entry.message.message.author;
    let name = if author.kind == ParticipantKind::User {
        Cow::Borrowed("You")
    } else {
        Cow::Owned(safe_text(&author.display_name))
    };
    let handle = author.kind == ParticipantKind::Agent;
    let suffix = if handle && duplicate {
        let start = author
            .id
            .0
            .char_indices()
            .rev()
            .nth(4)
            .map_or(0, |(start, _)| start);
        safe_text(&author.id.0[start..])
    } else {
        String::new()
    };
    let suffix_width = u16::from(!suffix.is_empty()) + text_width(&suffix) as u16;
    let decorations = u16::from(handle) + suffix_width;
    let model = ModelCaption::beside(
        entry.message.author_model.as_deref(),
        width,
        (text_width(&name) as u16).saturating_add(decorations),
        4 + decorations,
    );
    let name_width = width - model.as_ref().map_or(0, ModelCaption::width_with_separator);
    let mut label = String::new();
    if handle {
        label.push('@');
    }
    let show_suffix = !suffix.is_empty() && decorations <= name_width;
    let name_width = name_width - u16::from(handle) - if show_suffix { suffix_width } else { 0 };
    window::FittedCaption::fit(&name, name_width).push_to(&mut label);
    if show_suffix {
        label.push('·');
        label.push_str(&suffix);
    }
    if let Some(model) = model {
        model.push_after(&mut label);
    }
    label
}

fn history_body(area: Rect) -> (Rect, u16) {
    let (nick, gutter) = history_columns(area.width);
    (
        Rect {
            x: area.x + gutter,
            width: area.width - gutter,
            ..area
        },
        nick,
    )
}

fn history_columns(width: u16) -> (u16, u16) {
    if width < 34 {
        (0, 0)
    } else {
        let nick = MAX_NICK.min(width / 4);
        (nick, nick + 9)
    }
}

fn row(x: u16, y: u16, width: u16) -> Rect {
    Rect {
        x,
        y,
        width,
        height: 1,
    }
}

fn narrow_channels_button(width: u16, minimum_remaining: u16) -> (&'static str, u16) {
    if width >= minimum_remaining + 11 {
        ("[Channels]", 11)
    } else if width > 0 {
        ("≡", 1)
    } else {
        ("", 0)
    }
}

fn check_copy_size(bytes: usize, limit: usize) -> anyhow::Result<()> {
    anyhow::ensure!(
        bytes <= limit,
        "Selection exceeds clipboard payload limit; nothing sent"
    );
    Ok(())
}

/// Name a channel in a list. A channel without a summary is the vacant
/// coordinator thread.
pub(super) fn channel_label(id: &ChannelId, summary: Option<&ChannelSummary>) -> String {
    match summary {
        Some(summary) if summary.role_thread.is_some_and(|thread| thread.archived) => {
            let short: String = id.as_ref().chars().take(6).collect();
            format!("Archive {}", safe_text(&short))
        }
        Some(summary) => channel_name(summary),
        None => "#coordinator".into(),
    }
}

fn channel_name(summary: &ChannelSummary) -> String {
    let mut name = safe_text(&summary.name);
    if !summary.direct && !name.starts_with('#') {
        name.insert(0, '#');
    }
    if summary.role_thread.is_some_and(|thread| thread.archived) {
        name.push_str(" (archived)");
    }
    name
}

/// Name an addressee from this channel's roster, or from a post they left in it.
fn mention_name<'a>(
    id: &ParticipantId,
    members: &'a [ChannelRosterEntry],
    entries: &'a VecDeque<Entry>,
) -> Option<&'a str> {
    members
        .iter()
        .map(|member| &member.participant)
        .chain(entries.iter().map(|entry| &entry.message.message.author))
        .find(|participant| participant.id == *id)
        .map(|participant| participant.display_name.as_str())
}

fn sender_role(participant: &Participant) -> Role {
    match participant.kind {
        ParticipantKind::User => return Role::Accent,
        ParticipantKind::System => return Role::Muted,
        ParticipantKind::Agent => {}
    }
    let mut hash = DefaultHasher::new();
    participant.id.hash(&mut hash);
    [
        Role::Accent,
        Role::Info,
        Role::Secondary,
        Role::Success,
        Role::BrightInfo,
        Role::BrightAccent,
    ][(hash.finish() % 6) as usize]
}

fn role_style(theme: &Theme, role: Role, selected: bool) -> &Style {
    if selected {
        theme.selected_style(role)
    } else {
        theme.style(role)
    }
}

fn card_style(theme: &Theme, role: Role, background: ColorSource) -> Style {
    let mut style = theme.style(role).clone();
    style.background = match background {
        ColorSource::Rgb(color) => color,
        _ => theme.defaults().1,
    };
    style.background_source = background;
    style
}

fn style_cells(frame: &mut Frame, x: u16, y: u16, width: u16, style: &Style) {
    let Some(row) = frame.rows.get_mut(usize::from(y)) else {
        return;
    };
    let end = x.saturating_add(width).min(frame.size.cols);
    for cell in &mut row.cells[usize::from(x.min(end))..usize::from(end)] {
        cell.style.clone_from(style);
    }
}

#[cfg(test)]
impl Chat {
    /// Open a channel with one posted widget.
    pub(in crate::app) fn open_widget_post(&mut self) {
        tests::open_widget_post(self);
    }

    /// Open a channel with one posted widget and run it. Returns the daemon's end of its
    /// request for the script. It is never answered, so it closes when the widget ends.
    #[cfg(target_os = "linux")]
    pub(in crate::app) fn run_unanswered_widget(&mut self) -> std::os::unix::net::UnixStream {
        use std::os::unix::{fs::PermissionsExt, net::UnixListener};
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("channels.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let host = directory.path().join("host");
        std::fs::write(&host, b"").unwrap();
        std::fs::set_permissions(&host, PermissionsExt::from_mode(0o500)).unwrap();
        self.open_widget_post();
        self.paint.widget = inline_widget::InlineWidgets::with_host(
            host,
            crate::transport::Endpoint::registered_fixture(&socket, "fixture-session"),
        );
        let (sequence, image) = (1, 0);
        self.toggle_widget(inline_widget::Key { sequence, image }, false);
        assert_eq!(self.paint.widget.running_count(), 1);
        let (mut peer, _) = listener.accept().unwrap();
        let limit = Some(std::time::Duration::from_secs(5));
        peer.set_read_timeout(limit).unwrap();
        crate::transport::test_wire::read_request(&mut peer).unwrap();
        peer
    }

    /// Whether the last paint offers Run.
    pub(in crate::app) fn offers_run(&self) -> bool {
        let run = |hit| matches!(hit, Hit::WidgetControl { running: false, .. });
        self.paint.hits.iter().any(|&(_, hit)| run(hit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{
        App,
        chat::{Completion, Effect, Job, JobKind},
        tests::{attach_fixture, fixture, key, paint_test_toasts, size},
    };
    use bkpr_tui_framework::{
        ClientEvent, HitMap, ReplyDemux, Scene, Surface, SurfaceContent, decode_input,
    };
    use termwiz::input::InputParser;

    const BACKGROUNDS: [ColorSource; 3] = [
        ColorSource::Rgb([14, 15, 16]),
        ColorSource::Rgb([15, 22, 24]),
        ColorSource::Rgb([8, 9, 10]),
    ];

    fn open_channel(chat: &mut Chat, last_sequence: u64) {
        chat.attachment_span_support = super::super::AttachmentSpanSupport::Legacy;
        let id = ChannelId("fixture-channel".into());
        chat.open("workspace".into());
        chat.replace_catalog(HashMap::from([(
            id.clone(),
            ChannelSummary {
                id,
                workspace_id: "workspace".into(),
                name: "#desk".into(),
                membership: MembershipMode::WorkspaceWide,
                settings: ChannelSettings::default(),
                last_sequence,
                read_through: 0,
                unread_attention: false,
                direct: false,
                role_thread: None,
                unread_attention_count: 0,
                open_questions: None,
                question_change: 0,
            },
        )]));
    }

    pub(super) fn open_widget_post(chat: &mut Chat) {
        open_channel(chat, 1);
        let mut entry = attachment_post(1, &["card.psychoscript"]);
        entry.message.text = "![card](attachment:file-1-0)".into();
        entry.message.attachments[0]
            .file
            .as_mut()
            .unwrap()
            .mime_type = crate::channel_files::WIDGET_MIME.into();
        let entry = Entry::new(CopyAction::Save, entry.message);
        chat.active.as_mut().unwrap().history.entries = VecDeque::from([entry]);
    }

    fn hit_rect(chat: &Chat, hit: Hit) -> Option<Rect> {
        chat.paint
            .hits
            .iter()
            .find_map(|&(rect, candidate)| (candidate == hit).then_some(rect))
    }

    fn paint_plain_buttons(chat: &mut Chat, theme: &Theme) {
        let size = chat.surface().frame.size;
        let mut effects = graphics_frame(size);
        let mut graphics = crate::chrome_graphics::ChromeGraphics::new(None).unwrap();
        graphics.set_enabled(false);
        chat.paint_buttons(&mut effects, theme, &graphics);
    }

    fn rect_text(frame: &Frame, rect: Rect) -> String {
        frame.rows[usize::from(rect.y)].cells[usize::from(rect.x)..usize::from(rect.x + rect.width)]
            .iter()
            .map(|cell| cell.text.as_str())
            .collect()
    }

    fn paint_thread(chat: &mut Chat, size: Size, theme: &Theme) {
        chat.paint(
            Rect {
                width: size.cols,
                height: size.rows,
                ..Rect::default()
            },
            size,
            theme,
            false,
            false,
            true,
            BACKGROUNDS,
        );
    }

    fn alt_key(name: &str) -> bkpr_protocol::KeyEvent {
        bkpr_protocol::KeyEvent {
            modifiers: 4,
            ..key(name)
        }
    }

    fn attachment_post(sequence: u64, names: &[&str]) -> Entry {
        let attachments: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(slot, name)| AttachmentDescriptor {
                id: AttachmentId(format!("file-{sequence}-{slot}")),
                media_type: AttachmentMediaType::File,
                alt_text: None,
                byte_len: 113,
                file: Some(AttachmentFile {
                    session_id: "fixture-session".into(),
                    host_path: format!("/fixture/{name}").into(),
                    display_name: (*name).into(),
                    mime_type: "application/pdf".into(),
                    sha256: "0".repeat(64),
                    download_only: false,
                }),
            })
            .collect();
        Entry::new(
            CopyAction::Save,
            ChannelMessage {
                attachment_spans: Vec::new(),
                message: MessageSummary {
                    id: MessageId(format!("post-{sequence}")),
                    sequence,
                    author: Participant {
                        id: ParticipantId("user".into()),
                        kind: ParticipantKind::User,
                        display_name: "User".into(),
                    },
                    posted_at_ms: 0,
                    intent: PostIntent::Note,
                    mentions: Vec::new(),
                    mention_spans: Vec::new(),
                    coordinator_addressee: None,
                    event: None,
                    reply_to: None,
                    attachments: attachments.iter().map(|file| file.id.clone()).collect(),
                    source: None,
                    role: None,
                },
                text: String::new(),
                attachments,
                current_delegation: None,
                author_harness: None,
                author_model: None,
                question_form: None,
                question_answer: None,
            },
        )
    }

    fn question_post(sequence: u64, prefix: &str) -> ChannelMessage {
        let mut message = attachment_post(sequence, &[]).message;
        message.message.author = Participant {
            id: ParticipantId("mira".into()),
            kind: ParticipantKind::Agent,
            display_name: "Mira".into(),
        };
        message.message.intent = PostIntent::Question;
        let questions = vec![Question {
            id: "place".into(),
            ask: "Where should it go?".into(),
            kind: QuestionKind::Text,
            options: Vec::new(),
            other: true,
            optional: false,
        }];
        let (body, fallback_start) = Question::append_markdown(&questions, prefix).unwrap();
        message.text = body;
        message.question_form = Some(Box::new(QuestionForm {
            questions,
            fallback_start,
            state: QuestionState::Open,
            revision: 1,
            author_departed: false,
        }));
        message
    }

    fn chat_shows(chat: &Chat, text: &str) -> bool {
        chat.surface().frame.rows.iter().any(|row| {
            row.cells
                .iter()
                .map(|cell| cell.text.as_str())
                .collect::<String>()
                .contains(text)
        })
    }

    #[test]
    fn only_structured_questions_replace_the_exact_markdown_fallback() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 1);
        let theme = Theme::default();
        let mut message = question_post(1, "Café 👋\n\n```json\n{\"questions\":[]}\n```");
        chat.active.as_mut().unwrap().history.entries =
            VecDeque::from([Entry::new(CopyAction::Save, message.clone())]);

        paint_thread(&mut chat, size(), &theme);
        paint_plain_buttons(&mut chat, &theme);
        assert!(chat_shows(&chat, "Café"));
        assert!(chat_shows(&chat, r#"{"questions":[]}"#));
        assert!(chat_shows(&chat, "Where should it go?"));
        assert!(!chat_shows(&chat, "Reply to this message to answer."));
        assert!(hit_rect(&chat, Hit::QuestionForm(1)).is_some());
        assert!(chat.surface().frame.cursor.visible);
        assert!(
            hit_rect(&chat, Hit::Composer)
                .unwrap()
                .contains(chat.surface().frame.cursor.x, chat.surface().frame.cursor.y)
        );

        message.question_form = None;
        chat.active.as_mut().unwrap().history.entries =
            VecDeque::from([Entry::new(CopyAction::Save, message)]);
        chat.redraw();
        paint_thread(&mut chat, size(), &theme);
        paint_plain_buttons(&mut chat, &theme);
        assert!(chat_shows(&chat, "Reply to this message to answer."));
        assert!(hit_rect(&chat, Hit::QuestionForm(1)).is_none());
    }

    #[test]
    fn resizing_a_tall_question_keeps_the_focused_editor_caret_visible() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 1);
        let theme = Theme::default();
        let mut message = question_post(1, "The original post");
        let question = &mut message.question_form.as_mut().unwrap().questions[0];
        question.kind = QuestionKind::Text;
        question.options.clear();
        let target = questions::Target {
            id: message.message.id.clone(),
            sequence: 1,
        };
        let channel = chat.active.as_ref().unwrap().id.clone();
        let form = message.question_form.as_deref().unwrap();
        chat.questions.edit(&channel, &target, form).insert(
            form,
            0,
            &format!(
                "{}Last typed line",
                "Words near the start of the field.\n".repeat(12)
            ),
        );
        chat.active.as_mut().unwrap().history.entries =
            VecDeque::from([Entry::new(CopyAction::Save, message)]);
        chat.questions.focus = Some(QuestionFocus::Form(1));
        chat.questions.interaction.focused = Some(questions::Control::Input(0));

        for size in [
            size(),
            Size {
                cols: 43,
                rows: 16,
                ..size()
            },
        ] {
            paint_thread(&mut chat, size, &theme);
            paint_plain_buttons(&mut chat, &theme);
            let caret = &chat.surface().frame.cursor;
            assert!(caret.visible);
            assert!(
                chat.paint
                    .question_view(1)
                    .unwrap()
                    .area
                    .contains(caret.x, caret.y)
            );
            assert!(chat_shows(&chat, "Last typed line"));
        }
    }

    #[test]
    fn stale_question_receipts_neither_restore_controls_nor_use_old_geometry() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 1);
        let theme = Theme::default();
        let message = question_post(1, "");
        let open = message.question_form.as_deref().unwrap().clone();
        chat.active.as_mut().unwrap().history.entries =
            VecDeque::from([Entry::new(CopyAction::Save, message)]);
        paint_thread(&mut chat, size(), &theme);
        paint_plain_buttons(&mut chat, &theme);
        assert!(chat_shows(&chat, "Dismiss"));

        let withdrawn = QuestionForm {
            state: QuestionState::Withdrawn {
                at_ms: 0,
                reason: Some("No longer needed".into()),
            },
            revision: 2,
            ..open.clone()
        };
        let entry = &mut chat.active.as_mut().unwrap().history.entries[0];
        assert!(entry.replace_question(withdrawn.clone()));
        assert!(!entry.replace_question(open));
        assert!(
            chat.paint
                .question_view_current(1, &withdrawn, None, true)
                .is_none()
        );

        chat.redraw();
        paint_thread(&mut chat, size(), &theme);
        paint_plain_buttons(&mut chat, &theme);
        assert!(chat_shows(&chat, "No longer needed"));
        assert!(!chat_shows(&chat, "Dismiss"));
    }

    fn settle_question(chat: &mut Chat, sent: Effect, state: QuestionState) {
        use bkpr_protocol::channels::{ChannelResponse, QuestionReceipt};
        let Effect::Submit(
            JobKind::QuestionResolve {
                channel,
                target,
                focus_epoch,
            },
            _,
        ) = sent
        else {
            panic!("expected question submission");
        };
        let receipt = QuestionReceipt {
            channel_id: channel.clone(),
            message_id: target.id.clone(),
            accepted: true,
            state,
            revision: chat
                .active
                .as_ref()
                .unwrap()
                .history
                .entries
                .iter()
                .find(|entry| entry.sequence() == target.sequence)
                .unwrap()
                .message
                .question_form
                .as_ref()
                .unwrap()
                .revision
                + 1,
            author_departed: false,
            wake_count: 1,
        };
        chat.complete_question(
            channel,
            target,
            focus_epoch,
            Ok(Completion::Response(ChannelResponse::QuestionResolved {
                receipt,
            })),
        );
    }

    fn repeated_enter() -> bkpr_protocol::KeyEvent {
        bkpr_protocol::KeyEvent {
            action: bkpr_protocol::KeyAction::Repeat,
            ..key("Enter")
        }
    }

    #[test]
    fn held_enter_cannot_send_the_composer_or_activate_reopened_controls() {
        use crate::keyguide::{self, Action, ChatAction, Context};
        let mut chat = Chat::default();
        open_channel(&mut chat, 1);
        let theme = Theme::default();
        let mut message = question_post(1, "");
        message.question_form.as_mut().unwrap().questions[0].kind = QuestionKind::YesNo;
        let history = &mut chat.active.as_mut().unwrap().history;
        history.bytes = message.content_bytes();
        history.entries = VecDeque::from([Entry::new(CopyAction::Save, message)]);
        paint_thread(&mut chat, size(), &theme);
        chat.paste("Separate draft", false);
        chat.questions.focus = Some(QuestionFocus::Form(1));
        chat.questions.interaction.focused = Some(questions::Control::Dismiss);

        let dismiss = chat.key(&key("Enter"), false);
        assert!(matches!(chat.key(&repeated_enter(), false), Effect::None));
        settle_question(&mut chat, dismiss, QuestionState::Dismissed { at_ms: 0 });
        paint_thread(&mut chat, size(), &theme);
        paint_plain_buttons(&mut chat, &theme);
        assert_eq!(chat.context(), Context::ChatComposerResumed);
        assert!(chat.surface().frame.cursor.visible);
        assert!(!chat.supports(ChatAction::Back, false));
        assert_eq!(
            keyguide::lookup(chat.context(), &key("Escape")),
            Some(Action::Chat(ChatAction::ResumeComposer))
        );
        for enter in [repeated_enter(), key("Enter")] {
            assert!(matches!(chat.key(&enter, false), Effect::None));
        }
        assert_eq!(chat.current_draft().unwrap().input.value, "Separate draft");
        assert!(chat_shows(&chat, "Answer anyway"));

        chat.questions.focus = Some(QuestionFocus::Form(1));
        chat.questions.interaction.focused = Some(questions::Control::Dismiss);
        assert!(matches!(chat.key(&key("Enter"), false), Effect::None));
        assert_eq!(
            chat.questions.interaction.focused,
            Some(questions::Control::AnswerAnyway)
        );
        for enter in [repeated_enter(), key("Enter")] {
            assert!(matches!(chat.key(&enter, false), Effect::None));
        }
        paint_thread(&mut chat, size(), &theme);
        assert!(!chat_shows(&chat, "Write something else"));

        chat.question_enter_released();
        assert!(matches!(chat.key(&key("Enter"), false), Effect::None));
        paint_thread(&mut chat, size(), &theme);
        paint_plain_buttons(&mut chat, &theme);
        assert!(chat_shows(&chat, "Write something else"));
        for enter in [repeated_enter(), key("Enter")] {
            assert!(matches!(chat.key(&enter, false), Effect::None));
        }
        chat.question_enter_released();
        let answer = chat.key(&key("Enter"), false);
        settle_question(
            &mut chat,
            answer,
            QuestionState::Answered {
                answer_id: MessageId("saved-answer".into()),
                at_ms: 0,
                answers: QuestionAnswers::default(),
            },
        );
        assert!(matches!(chat.key(&repeated_enter(), false), Effect::None));

        chat.key(
            &bkpr_protocol::KeyEvent {
                text: "!".into(),
                ..key("Digit1")
            },
            false,
        );
        assert_eq!(chat.context(), Context::Chat);
        assert_eq!(chat.current_draft().unwrap().input.value, "Separate draft!");
        assert!(matches!(
            chat.key(&key("Enter"), false),
            Effect::Submit(JobKind::Send(_), _)
        ));
    }

    #[test]
    fn remote_answer_keeps_keyboard_ownership_until_escape() {
        use crate::keyguide::{self, Action, ChatAction, Context};
        let mut chat = Chat::default();
        open_channel(&mut chat, 1);
        let theme = Theme::default();
        let message = question_post(1, "");
        let open = message.question_form.as_deref().unwrap().clone();
        chat.active.as_mut().unwrap().history.entries =
            VecDeque::from([Entry::new(CopyAction::Save, message)]);
        paint_thread(&mut chat, size(), &theme);
        chat.paste("Keep this draft", false);
        chat.questions.focus = Some(QuestionFocus::Form(1));
        chat.questions.interaction.focused = Some(questions::Control::Input(0));
        chat.paste_question("An unfinished answer", false);

        let entry = &mut chat.active.as_mut().unwrap().history.entries[0];
        assert!(entry.replace_question(QuestionForm {
            state: QuestionState::Answered {
                answer_id: MessageId("answered-elsewhere".into()),
                at_ms: 0,
                answers: QuestionAnswers::default(),
            },
            revision: 2,
            ..open
        }));
        for enter in [repeated_enter(), key("Enter")] {
            assert!(matches!(chat.key(&enter, false), Effect::None));
        }
        chat.key(
            &bkpr_protocol::KeyEvent {
                text: "z".into(),
                ..key("KeyZ")
            },
            false,
        );
        assert_eq!(chat.context(), Context::ChatQuestionReview);
        assert_eq!(
            keyguide::lookup(chat.context(), &key("Escape")),
            Some(Action::Chat(ChatAction::Back))
        );
        assert_eq!(keyguide::lookup(chat.context(), &key("Enter")), None);
        assert_eq!(chat.current_draft().unwrap().input.value, "Keep this draft");
        chat.key(&key("Escape"), false);
        paint_thread(&mut chat, size(), &theme);
        assert!(chat.surface().frame.cursor.visible);
        assert!(matches!(
            chat.key(&key("Enter"), false),
            Effect::Submit(JobKind::Send(_), _)
        ));
    }

    fn painted_button(chat: &Chat, caption: &str) -> (u16, u16) {
        chat.surface()
            .frame
            .rows
            .iter()
            .enumerate()
            .find_map(|(y, row)| {
                row.cells
                    .windows(caption.len())
                    .position(|cells| {
                        cells
                            .iter()
                            .zip(caption.bytes())
                            .all(|(cell, byte)| cell.text.as_bytes() == [byte])
                    })
                    .map(|x| (x as u16, y as u16))
            })
            .unwrap_or_else(|| panic!("missing button {caption}"))
    }

    fn click_question(chat: &mut Chat, point: (u16, u16)) -> Effect {
        use bkpr_protocol::MouseAction;
        chat.observe_question_pointer(point);
        let (handled, _) = chat.question_pointer(Some(point), MouseAction::Press, false);
        assert!(handled);
        chat.question_pointer(Some(point), MouseAction::Release, false)
            .1
    }

    #[test]
    fn a_reflowed_question_button_cannot_inherit_a_stationary_click() {
        use bkpr_protocol::channels::QuestionAction;
        let theme = Theme::default();
        for tail in [true, false] {
            let mut chat = Chat::default();
            open_channel(&mut chat, if tail { 2 } else { 3 });
            let mut preceding = attachment_post(1, &[]).message;
            preceding.text = "Before the question.\n\n".repeat(32);
            let mut asked = question_post(2, "Decision context");
            let question = &mut asked.question_form.as_mut().unwrap().questions[0];
            question.kind = QuestionKind::YesNo;
            question.other = false;
            let history = &mut chat.active.as_mut().unwrap().history;
            history.entries = [preceding, asked]
                .map(|message| Entry::new(CopyAction::Save, message))
                .into();
            if !tail {
                let mut following = attachment_post(3, &[]).message;
                following.text = "After the question.\n\n".repeat(32);
                history
                    .entries
                    .push_back(Entry::new(CopyAction::Save, following));
                history.pause_at(2, 3);
            }
            history.bytes = history
                .entries
                .iter()
                .map(|entry| entry.message.content_bytes())
                .sum();

            let repaint = |chat: &mut Chat| {
                paint_thread(chat, size(), &theme);
                paint_plain_buttons(chat, &theme);
            };
            repaint(&mut chat);
            let (dismiss, y) = painted_button(&chat, "[Dismiss]");
            let dismiss_point = (dismiss + 3, y);
            let dispatched = click_question(&mut chat, dismiss_point);
            settle_question(&mut chat, dispatched, QuestionState::Dismissed { at_ms: 0 });
            repaint(&mut chat);

            let (reopen, new_y) = painted_button(&chat, "[Answer anyway]");
            assert_eq!(y, new_y);
            assert!((reopen..reopen + 15).contains(&dismiss_point.0));
            for _ in 0..3 {
                assert!(matches!(
                    click_question(&mut chat, dismiss_point),
                    Effect::None
                ));
                repaint(&mut chat);
                assert!(chat_shows(&chat, "[Answer anyway]"));
                assert!(!chat_shows(&chat, "[Yes]"));
            }

            let point = (reopen + 7, y);
            assert!(matches!(click_question(&mut chat, point), Effect::None));
            repaint(&mut chat);
            let (yes, yes_y) = painted_button(&chat, "[Yes]");
            let effect = if tail {
                assert_eq!(y, yes_y);
                assert!((yes..yes + 5).contains(&point.0));
                for _ in 0..3 {
                    assert!(matches!(click_question(&mut chat, point), Effect::None));
                    repaint(&mut chat);
                }
                chat.observe_question_pointer((point.0 - 8, y));
                click_question(&mut chat, point)
            } else {
                chat.key(&key("Enter"), false)
            };
            let Effect::Submit(
                JobKind::QuestionResolve { .. },
                Job::Request(ChannelRequest::ResolveQuestion {
                    action: QuestionAction::Answer { answers },
                    ..
                }),
            ) = effect
            else {
                panic!("a deliberate gesture must submit an answer");
            };
            assert_eq!(answers["place"].selected, ["Yes"]);
        }
    }

    #[test]
    fn answer_links_replace_the_fallback_until_details_are_needed() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 2);
        let theme = Theme::default();
        let mut message = attachment_post(2, &[]).message;
        let question = MessageId("post-1".into());
        message.message.reply_to = Some(question.clone());
        message.question_answer = Some(Box::new(AnsweredQuestion {
            question,
            question_sequence: 1,
            asker: Participant {
                id: ParticipantId("mira".into()),
                kind: ParticipantKind::Agent,
                display_name: "Mi\u{1b}\u{10eeee}ra".into(),
            },
            answers: QuestionAnswers::default(),
        }));
        message.text = "**Answer details**".into();
        chat.active.as_mut().unwrap().history.entries =
            VecDeque::from([Entry::new(CopyAction::Save, message)]);

        paint_thread(&mut chat, size(), &theme);
        paint_plain_buttons(&mut chat, &theme);
        assert!(chat_shows(&chat, "You answered Mira"));
        assert!(!chat_shows(&chat, "Answer details"));
        assert_eq!(chat.paint.visible_answers().collect::<Vec<_>>(), [2]);

        chat.active.as_mut().unwrap().history.entries[0].show_answer_details();
        chat.redraw();
        paint_thread(&mut chat, size(), &theme);
        paint_plain_buttons(&mut chat, &theme);
        assert!(chat_shows(&chat, "Question unavailable"));
        assert!(chat_shows(&chat, "Answer details"));
        assert_eq!(chat.paint.visible_answers().collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn oldest_question_button_does_not_replace_latest_or_depend_on_attention() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 1);
        let theme = Theme::default();
        let channel = chat.summary().unwrap().id.clone();
        let active = chat.active.as_mut().unwrap();
        active.history.entries =
            VecDeque::from([Entry::new(CopyAction::Save, question_post(1, ""))]);
        active.history.anchor = Some(Anchor {
            sequence: 1,
            line: 0,
        });
        chat.catalog.get_mut(&channel).unwrap().open_questions = Some(OpenQuestions {
            count: 2,
            oldest: MessageId("post-1".into()),
            oldest_sequence: 1,
            needs_attention: false,
        });

        paint_thread(&mut chat, size(), &theme);
        paint_plain_buttons(&mut chat, &theme);
        let oldest = hit_rect(&chat, Hit::OldestQuestion).unwrap();
        let latest = hit_rect(&chat, Hit::Latest).unwrap();
        assert_ne!(oldest.y, latest.y);
        assert_eq!(
            chat.paint.hit(oldest.x, oldest.y),
            Some(Hit::OldestQuestion)
        );
        assert_eq!(chat.paint.hit(latest.x, latest.y), Some(Hit::Latest));
        assert!(chat_shows(&chat, "2 questions"));
        assert!(!chat_shows(&chat, "?2 #desk"));

        chat.catalog
            .get_mut(&channel)
            .unwrap()
            .open_questions
            .as_mut()
            .unwrap()
            .needs_attention = true;
        chat.redraw();
        paint_thread(&mut chat, size(), &theme);
        paint_plain_buttons(&mut chat, &theme);
        assert!(chat_shows(&chat, "?2 #desk"));

        chat.catalog.get_mut(&channel).unwrap().role_thread =
            Some(bkpr_protocol::roles::RoleThread {
                role: bkpr_protocol::roles::WorkspaceRole::Coordinator,
                archived: true,
            });
        chat.redraw();
        paint_thread(&mut chat, size(), &theme);
        paint_plain_buttons(&mut chat, &theme);
        assert!(hit_rect(&chat, Hit::OldestQuestion).is_none());
        assert!(!chat.supports(crate::keyguide::ChatAction::OldestQuestion, false));
        assert!(!chat_shows(&chat, "?2 #desk"));
    }

    #[test]
    fn revealing_a_form_keeps_fitting_header_prose_and_first_control_at_the_tail() {
        use bkpr_protocol::{HarnessModel, HarnessModelKind};

        let mut earlier = attachment_post(1, &[]).message;
        earlier.text = "Earlier message".into();
        let mut message = question_post(2, "Use the fixture workspace.");
        message.message.posted_at_ms = (8 * 60 + 17) * 60_000;
        message.author_model = Some(Arc::new(HarnessModel {
            kind: HarnessModelKind::LastUsed,
            id: "fixture-model".into(),
            provider: None,
            label: Some("Fixture Model".into()),
        }));
        let mut entries = VecDeque::from([
            Entry::new(CopyAction::Save, earlier),
            Entry::new(CopyAction::Save, message),
        ]);
        let channel = ChannelId("fixture-channel".into());
        let theme = Theme::default();
        let state = questions::State::default();

        for height in [6, 12] {
            let history = Rect {
                width: 64,
                height,
                ..Rect::default()
            };
            let mut paint = Paint {
                history,
                surface: UiSurface::new(history.size(size())),
                ..Paint::default()
            };
            paint.queue_question_reveal(2);
            let anchor = paint_history(
                &mut paint,
                &mut entries,
                &[],
                &mut chat_images::Cache::default(),
                &mut Vec::new(),
                &channel,
                None,
                &theme,
                false,
                Some((&state, true)),
            );
            assert_eq!(
                anchor.map(|anchor| (anchor.sequence, anchor.line)),
                Some((2, 0))
            );
            assert_eq!(
                paint.initial_question_focus,
                Some((2, questions::Control::Input(0)))
            );
            let viewport = paint.question_view(2).unwrap();
            let form = entries[1].message.question_form.as_deref().unwrap();
            let mut interaction = form::Interaction::default();
            interaction.focused = Some(questions::Control::Input(0));
            let cursor = questions::with_layout(form, None, viewport.area.width, true, |layout| {
                layout.paint(
                    &mut paint.surface.frame,
                    viewport,
                    &theme,
                    &interaction,
                    |_, _, _| false,
                )
            })
            .unwrap();
            assert!(viewport.area.contains(cursor.x, cursor.y));
            if height == 6 {
                assert_eq!(paint.start, paint.ranges[1].start);
                assert_eq!(cursor.y, height - 1);
            } else {
                assert_eq!(paint.start, paint.tail);
                assert!(paint.start < paint.ranges[1].start);
            }
            let text = (0..height)
                .map(|y| rect_text(&paint.surface.frame, row(0, y, history.width)))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("08:17"));
            assert!(text.contains("@Mira · Fixture Model"));
            assert!(text.contains("? Question"));
            assert!(text.contains("Use the fixture workspace."));
            assert!(text.contains("Where should it go?"));
        }
    }

    #[test]
    fn answer_link_keeps_fitting_context_or_shows_the_start_of_a_tall_answer() {
        use bkpr_protocol::channels::QuestionAnswer;

        let theme = Theme::default();
        for tall in [false, true] {
            let mut chat = Chat::default();
            open_channel(&mut chat, 3);
            let mut prose = "Original question context".to_owned();
            if tall {
                prose.push_str(&"\n\nMore original context".repeat(32));
            }
            let mut asked = question_post(1, &prose);
            asked.message.posted_at_ms = (8 * 60 + 17) * 60_000;
            let mut answered = attachment_post(3, &[]).message;
            let answers = QuestionAnswers::from([(
                "place".into(),
                QuestionAnswer {
                    text: Some("\n\nFirst saved answer line\nSecond saved answer line".into()),
                    ..Default::default()
                },
            )]);
            let form = asked.question_form.as_mut().unwrap();
            if tall {
                form.questions.insert(
                    0,
                    Question {
                        id: "omitted".into(),
                        ask: "An earlier optional prompt".repeat(20),
                        optional: true,
                        ..form.questions[0].clone()
                    },
                );
            }
            form.state = QuestionState::Answered {
                answer_id: answered.message.id.clone(),
                answers: answers.clone(),
                at_ms: 0,
            };
            answered.message.reply_to = Some(asked.message.id.clone());
            answered.question_answer = Some(Box::new(AnsweredQuestion {
                question: asked.message.id.clone(),
                question_sequence: 1,
                asker: asked.message.author.clone(),
                answers,
            }));
            let mut filler = attachment_post(2, &[]).message;
            filler.text = "Between the form and the answer post\n\n".repeat(32);
            chat.active.as_mut().unwrap().history.entries = [asked, filler, answered]
                .map(|message| Entry::new(CopyAction::Save, message))
                .into();

            paint_thread(&mut chat, size(), &theme);
            paint_plain_buttons(&mut chat, &theme);
            assert!(chat_shows(&chat, "You answered Mira"));
            assert!(!chat_shows(&chat, "First saved answer line"));
            chat.paste("Unsent composer draft", false);
            chat.key(&alt_key("KeyY"), false);
            chat.key(&key("Enter"), false);

            paint_thread(&mut chat, size(), &theme);
            paint_plain_buttons(&mut chat, &theme);
            assert!(chat_shows(&chat, "First saved answer line"));
            assert!(chat_shows(&chat, "Second saved answer line"));
            assert!(chat_shows(&chat, "Unsent composer draft"));
            assert_eq!(chat.context(), crate::keyguide::Context::ChatQuestionReview);
            assert_eq!(chat_shows(&chat, "08:17"), !tall);
            assert_eq!(chat_shows(&chat, "@Mira"), !tall);
            assert_eq!(chat_shows(&chat, "Original question context"), !tall);
            assert!(!chat_shows(&chat, "An earlier optional prompt"));
        }
    }

    #[test]
    fn revealing_a_form_skips_long_post_prose_and_clips_at_the_bottom() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 1);
        let theme = Theme::default();
        let terminal = Size {
            cols: 32,
            rows: 8,
            ..size()
        };
        let message = question_post(1, &"Additional context. ".repeat(100));
        let active = chat.active.as_mut().unwrap();
        active.history.entries = VecDeque::from([Entry::new(CopyAction::Save, message)]);
        active.history.anchor = Some(Anchor {
            sequence: 1,
            line: 0,
        });
        chat.questions.focus = Some(QuestionFocus::Form(1));
        chat.paint.queue_question_reveal(1);

        paint_thread(&mut chat, terminal, &theme);
        paint_plain_buttons(&mut chat, &theme);
        let view = chat.paint.question_view(1).unwrap();
        assert!(view.area.y + view.area.height <= chat.paint.history.y + chat.paint.history.height);
        assert!(chat.active.as_ref().unwrap().history.anchor.unwrap().line > 1);
        let cursor = &chat.surface().frame.cursor;
        assert!(cursor.visible && view.area.contains(cursor.x, cursor.y));
        chat.questions.interaction.focused = Some(questions::Control::Dismiss);
        chat.paint
            .keep_question_control_visible(1, questions::Control::Dismiss);
        chat.redraw();
        paint_thread(&mut chat, terminal, &theme);
        paint_plain_buttons(&mut chat, &theme);
        assert!(chat_shows(&chat, "Dismiss"));
    }

    struct AttachmentPaint {
        size: Size,
        host: bkpr_tui_framework::ColorProbe,
        theme: Theme,
        backgrounds: [ColorSource; 3],
        graphics: crate::chrome_graphics::ChromeGraphics,
        inlays: Frame,
        effects: Frame,
    }

    impl AttachmentPaint {
        fn new(size: Size) -> Self {
            let mut host = bkpr_tui_framework::ColorProbe::default();
            let query = host.graphics.begin();
            let query = std::str::from_utf8(&query).unwrap();
            let id = query.split("i=").nth(1).unwrap().split(',').next().unwrap();
            host.feed(format!("graphics;Gi={id};OK").as_bytes());
            host.feed(b"10;rgb:ffff/ffff/ffff");
            host.feed(b"11;rgb:2222/2222/2222");
            host.feed(b"4;6;rgb:0000/ffff/ffff");
            host.truecolor = true;
            let mut theme = Theme::default();
            crate::appearance::update_theme(&mut theme, &host);
            Self {
                size,
                backgrounds: crate::appearance::chat_backgrounds(&host)
                    .unwrap()
                    .map(ColorSource::Rgb),
                host,
                theme,
                graphics: crate::chrome_graphics::ChromeGraphics::new(None).unwrap(),
                inlays: graphics_frame(size),
                effects: graphics_frame(size),
            }
        }

        fn load_materials(&mut self) {
            self.graphics.prepare(&self.host, self.size, &[]);
            // Fixture readiness deadline, not a latency expectation.
            let _ = bkpr_unix::readable(self.graphics.wake_fd(), std::time::Duration::from_secs(5));
            assert!(self.graphics.drain().unwrap(), "no material publication");
        }

        fn rect(&self) -> Rect {
            Rect {
                width: self.size.cols,
                height: self.size.rows,
                ..Rect::default()
            }
        }

        fn paint_cells(&self, chat: &mut Chat) {
            chat.paint(
                self.rect(),
                self.size,
                &self.theme,
                false,
                self.host.graphics.supported(),
                true,
                self.backgrounds,
            );
        }

        fn paint(&mut self, chat: &mut Chat) {
            self.paint_cells(chat);
            self.inlays.images.clear();
            self.inlays.placements.clear();
            let rect = self.rect();
            let ready = self.graphics.decorate_chat_panes(
                &mut self.inlays,
                rect,
                chat.inlays(),
                1,
                chat.decoration_cutouts(),
            );
            chat.set_graphical_inlays(ready, &self.theme);
            chat.paint_buttons(&mut self.effects, &self.theme, &self.graphics);
        }
    }

    fn thread_with_posts(entries: VecDeque<Entry>) -> Chat {
        let mut chat = Chat::default();
        open_channel(&mut chat, entries.back().unwrap().sequence());
        let history = &mut chat.active.as_mut().unwrap().history;
        history.entries = entries;
        history.loaded = true;
        chat
    }

    fn type_x() -> bkpr_protocol::KeyEvent {
        let mut event = key("KeyX");
        event.text = "x".into();
        event
    }

    #[test]
    fn painted_chat_divider_stays_a_muted_neighbour_in_light_and_dark() {
        let size = Size {
            cols: 100,
            rows: 30,
            ..size()
        };
        for fill in [[14, 15, 16], [247, 243, 232]] {
            let mut post = attachment_post(1, &[]);
            post.message.text = "divider".into();
            let mut chat = thread_with_posts(VecDeque::from([post]));
            let theme = Theme::default();
            let backgrounds = [
                ColorSource::Rgb(fill),
                ColorSource::Rgb([1, 2, 3]),
                ColorSource::Rgb([4, 5, 6]),
            ];
            chat.paint(
                Rect {
                    width: size.cols,
                    height: size.rows,
                    ..Rect::default()
                },
                size,
                &theme,
                false,
                false,
                true,
                backgrounds,
            );
            let frame = &chat.surface().frame;
            let (y, x) = frame
                .rows
                .iter()
                .enumerate()
                .find_map(|(y, row)| {
                    row.cells
                        .iter()
                        .position(|cell| cell.text == "│")
                        .map(|x| (y, x))
                })
                .expect("painted divider");
            let cell = &frame.rows[y].cells[x];
            assert_eq!(cell.style.background_source, ColorSource::Rgb(fill));
            let adjacent = &frame.rows[y].cells[if x > 0 { x - 1 } else { x + 1 }];
            let ColorSource::Rgb(adjacent_fill) = adjacent.style.background_source else {
                panic!("painted divider has an RGB adjacent fill");
            };
            assert_eq!(adjacent_fill, fill);
            let actual_fill = adjacent_fill;
            let foreground = cell.style.foreground;
            assert_eq!(
                foreground,
                crate::appearance::chat_divider_ink(fill),
                "{fill:?}"
            );
            let delta = foreground
                .into_iter()
                .zip(actual_fill)
                .map(|(a, b)| a.abs_diff(b))
                .max()
                .unwrap();
            assert!((1..=32).contains(&delta), "{fill:?} -> {foreground:?}");
            let intent = bkpr_tui_framework::color::Intent::Divider;
            let ratio = intent.metric().measure(foreground, actual_fill);
            let (min, max) = intent.bounds();
            assert!((min..=max).contains(&ratio), "{fill:?}: {ratio}");
        }
    }

    #[test]
    fn scrolling_a_focused_card_out_of_view_finishes_the_frame_and_returns_the_caret() {
        let target = CardKey {
            sequence: 1,
            slot: 0,
        };
        let mut entries = VecDeque::from([attachment_post(1, &["first.pdf"])]);
        entries.extend((2..40).map(|sequence| attachment_post(sequence, &[])));
        entries.push_back(attachment_post(40, &["last.pdf"]));
        let mut chat = thread_with_posts(entries);
        chat.active.as_mut().unwrap().history.anchor = Some(Anchor {
            sequence: 1,
            line: 0,
        });
        let mut renderer = AttachmentPaint::new(size());
        renderer.paint(&mut chat);
        chat.focus_card(target);
        renderer.paint(&mut chat);
        assert!(chat.paint.has_hit(Hit::FileAction(target, 0)));
        assert!(!chat.surface().frame.cursor.visible);

        chat.scroll(isize::MAX);
        chat.redraw();
        renderer.paint(&mut chat);
        assert!(!chat.paint.has_hit(Hit::File(target)));
        assert!(!chat.paint.has_hit(Hit::FileAction(target, 0)));
        assert!(!chat.file_focused());
        assert!(!chat.paint.cards.visible.is_empty());
        let cursor = &chat.surface().frame.cursor;
        assert!(cursor.visible);
        let (x, y) = (cursor.x, cursor.y);

        chat.key(&type_x(), false);
        renderer.paint(&mut chat);
        let cells = &chat.surface().frame.rows[usize::from(y)].cells;
        assert_eq!(cells[usize::from(x)].text, "x");
        assert_eq!(chat.surface().frame.cursor.x, x + 1);
    }

    #[test]
    fn retained_card_cells_and_placements_follow_material_readiness() {
        let target = CardKey {
            sequence: 1,
            slot: 0,
        };
        let mut chat = thread_with_posts(VecDeque::from([attachment_post(1, &["a-file.pdf"])]));
        let mut renderer = AttachmentPaint::new(size());
        renderer.paint(&mut chat);
        let card = chat
            .paint
            .hits
            .iter()
            .find_map(|&(rect, hit)| (hit == Hit::File(target)).then_some(rect))
            .unwrap();
        chat.update_button_pointer(Some((card.x, card.y)));
        renderer.paint(&mut chat);
        let action = Hit::FileAction(target, 0);
        assert!(chat.paint.has_hit(action));
        let card_cells = |chat: &Chat| {
            let rows = &chat.surface().frame.rows;
            let start = usize::from(card.x);
            let end = start + usize::from(card.width);
            rows[usize::from(card.y)..usize::from(card.y + card.height)]
                .iter()
                .map(|r| r.cells[start..end].to_vec())
                .collect::<Vec<_>>()
        };
        let plain_card = card_cells(&chat);
        assert!(renderer.effects.placements.is_empty());

        renderer.load_materials();
        renderer.paint(&mut chat);
        let rich_card = card_cells(&chat);
        let rich_effects = renderer.effects.clone();
        assert!(rich_effects.placements.iter().any(|p| {
            u16::try_from(p.col)
                .ok()
                .zip(u16::try_from(p.row).ok())
                .is_some_and(|(x, y)| card.contains(x, y))
        }));
        assert_ne!(rich_card, plain_card);
        assert!(chat.paint.has_hit(action));

        chat.key(&type_x(), false);
        renderer.paint(&mut chat);
        assert_eq!(card_cells(&chat), rich_card);
        assert_eq!(renderer.effects, rich_effects);
        chat.redraw();
        renderer.paint(&mut chat);
        assert_eq!(card_cells(&chat), rich_card);
        assert_eq!(renderer.effects, rich_effects);

        let button = chat
            .paint
            .hits
            .iter()
            .find_map(|&(rect, hit)| (hit == action).then_some(rect))
            .unwrap();
        chat.update_button_pointer(Some((button.x, button.y)));
        renderer.paint(&mut chat);
        let hovered = renderer.effects.placements.clone();
        assert_ne!(hovered, rich_effects.placements);
        assert!(chat.press_button());
        renderer.paint(&mut chat);
        assert_ne!(renderer.effects.placements, hovered);
        chat.cancel_button_press();
        chat.update_button_pointer(Some((card.x, card.y)));
        renderer.paint(&mut chat);
        assert_eq!(renderer.effects, rich_effects);

        renderer.graphics.set_enabled(false);
        renderer.paint(&mut chat);
        assert_eq!(card_cells(&chat), plain_card);
        assert!(renderer.effects.placements.is_empty());
        assert!(chat.paint.has_hit(action));
    }

    #[test]
    fn posted_file_grid_keeps_message_rows_and_focus_through_resize_and_clip() {
        let mut entries = VecDeque::from([
            attachment_post(1, &["first.pdf", "second.pdf", "third.pdf"]),
            attachment_post(2, &["fourth.pdf"]),
        ]);
        let mut history = Rect {
            x: 2,
            y: 1,
            width: 80,
            height: 20,
        };
        let mut anchor = None;
        let paint = |entries: &mut VecDeque<Entry>, history: Rect, anchor, focus| {
            let mut paint = Paint {
                history,
                surface: UiSurface::new(Size {
                    cols: history.x + history.width,
                    rows: history.y + history.height,
                    ..size()
                }),
                ..Paint::default()
            };
            paint.cards.focus = focus;
            let _ = paint_history(
                &mut paint,
                entries,
                &[],
                &mut chat_images::Cache::default(),
                &mut Vec::new(),
                &ChannelId("fixture-channel".into()),
                anchor,
                &Theme::default(),
                false,
                None,
            );
            paint
        };
        let file_hit = |paint: &Paint, sequence, slot| {
            let key = CardKey { sequence, slot };
            paint
                .hits
                .iter()
                .find_map(|&(rect, hit)| (hit == Hit::File(key)).then_some(rect))
                .unwrap()
        };
        let target = CardKey {
            sequence: 1,
            slot: 1,
        };
        let focus = Some((target, 0));
        let wide = paint(&mut entries, history, anchor, focus);
        let x = history.x + history_columns(history.width).1;
        let y = history.y;
        let first = file_hit(&wide, 1, 0);
        let second = file_hit(&wide, 1, 1);
        let third = file_hit(&wide, 1, 2);
        assert_eq!((first.x, first.y), (x, y));
        assert_eq!(second.y, first.y);
        assert!(second.x > first.x + first.width);
        assert_eq!((third.x, third.y), (x, first.y + first.height));
        assert!(file_hit(&wide, 2, 0).y > third.y + third.height);
        assert_eq!(wide.rendered, [1, 2]);
        assert!(wide.has_hit(Hit::FileAction(target, 0)));

        history.width = 46;
        history.height = 6;
        let gutter = history_columns(history.width).1;
        entries[0].wrap(
            (history.width - gutter, false, (8, 16)),
            (0, true),
            |_| None,
            |_| 0,
        );
        let clipped_start = 1;
        anchor = Some(Anchor {
            sequence: 1,
            line: clipped_start,
        });
        let mut narrow = paint(&mut entries, history, anchor, wide.cards.focus);
        let x = history.x + gutter;
        assert_eq!(narrow.start, clipped_start);
        let first = file_hit(&narrow, 1, 0);
        let second = file_hit(&narrow, 1, 1);
        let third = file_hit(&narrow, 1, 2);
        assert_eq!(
            (first.x, first.y, first.height),
            (x, y, tile::Dimensions::HEIGHT - 1)
        );
        assert_eq!((second.x, second.y), (x, first.y + first.height));
        assert_eq!(
            (third.x, third.y, third.height),
            (x, second.y + second.height, 1)
        );
        assert!(narrow.rendered.is_empty());
        assert!(!narrow.cards.discard_hidden_focus());
        assert_eq!(narrow.cards.focus, focus);
        assert!(narrow.has_hit(Hit::FileAction(target, 0)));
        assert!(!narrow.has_hit(Hit::FileAction(
            CardKey {
                sequence: 1,
                slot: 0
            },
            0
        )));
    }

    #[test]
    fn download_toasts_once_without_displacing_history_or_composer() {
        use crate::attachment_desktop::{Action, Receipt};

        for reading_history in [false, true] {
            let (mut app, _) = fixture();
            open_channel(&mut app.chat, 0);
            let channel = app.chat.summary().unwrap().id.clone();
            if reading_history {
                app.chat.active.as_mut().unwrap().history.anchor = Some(Anchor {
                    sequence: 1,
                    line: 0,
                });
            }
            let size = size();
            let theme = Theme::default();
            paint_thread(&mut app.chat, size, &theme);
            let history = app.chat.paint.history;
            let inlays = app.chat.inlays().to_vec();
            let hit = (history.x, history.y + history.height);
            assert_eq!(
                app.chat.paint.hit(hit.0, hit.1) == Some(Hit::Latest),
                reading_history
            );

            let file = AttachmentDescriptor {
                id: AttachmentId("image".into()),
                media_type: AttachmentMediaType::Png,
                alt_text: None,
                byte_len: 12,
                file: None,
            };
            let path = std::path::PathBuf::from("/client/file.png");
            let Effect::Submit(kind, _) = app.chat.file_job(
                channel,
                file.clone(),
                Action::Download {
                    path: path.clone(),
                    overwrite: false,
                    create_base: None,
                },
            ) else {
                panic!("expected the download to start");
            };
            let key = app.chat.track(kind);
            assert!(app.toasts.lock().unwrap().is_empty());
            app.backgrounded = true;
            app.complete_chat(
                &key,
                Ok(Completion::File(file.id, Receipt::DownloadedPath(path))),
            );
            app.complete_chat(&key, Err(anyhow::anyhow!("duplicate completion")));

            paint_thread(&mut app.chat, size, &theme);
            assert_eq!(app.chat.paint.history, history);
            assert_eq!(app.chat.inlays(), inlays.as_slice());
            assert_eq!(
                app.chat.paint.hit(hit.0, hit.1) == Some(Hit::Latest),
                reading_history
            );
            paint_test_toasts(&mut app, size);
            let toasts = app.toasts.lock().unwrap();
            assert_eq!(toasts.cards().count(), 1);
            let card = toasts.cards().next().unwrap();
            assert!(card.action.is_none());
            let title: String = card
                .surface
                .frame
                .rows
                .iter()
                .flat_map(|row| &row.cells)
                .map(|cell| cell.text.as_str())
                .collect();
            assert!(title.contains("session 0: Saved to /client/file.png"));
        }
    }

    #[test]
    fn read_marker_failure_keeps_typed_details_and_only_offers_a_scoped_mark() {
        for channel_visible in [true, false] {
            let (mut app, _) = fixture();
            open_channel(&mut app.chat, 12);
            let channel = app.chat.summary().unwrap().id.clone();
            let key = app.chat.track(JobKind::Mark {
                channel,
                through: 12,
            });
            if !channel_visible {
                app.chat.close();
            }
            app.complete_chat(
                &key,
                Err(crate::transport::mark_outcome_unknown(anyhow::anyhow!(
                    "lost read-position receipt"
                ))),
            );
            app.complete_chat(&key, Err(anyhow::anyhow!("duplicate completion")));
            paint_test_toasts(&mut app, size());
            let toasts = app.toasts.lock().unwrap();
            assert_eq!(toasts.cards().count(), 1);
            let card = toasts.cards().next().unwrap();
            assert!(card.action.is_some());
            let diagnostics = app.diagnostics.lock().unwrap();
            let diagnostic = diagnostics
                .get(diagnostics.for_toast(card.id).unwrap())
                .unwrap();
            assert_eq!(
                diagnostic.outcome,
                crate::app::diagnostics::Outcome::Unknown
            );
            assert!(diagnostic.details.contains("lost read-position receipt"));
            assert_eq!(diagnostic.summary.contains("Alt-m"), channel_visible);
            assert!(!diagnostic.summary.contains("Don't repeat"));
        }
    }

    #[test]
    fn attaching_requires_an_explicit_literal_path_confirmation() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        let literal = "  ~/new dir/$HOME\\photo.png  ";
        chat.paste(literal, false);
        assert_eq!(chat.current_draft().unwrap().input.value, literal);
        assert_eq!(chat.active_file_count(), 0);

        let attach = alt_key("KeyA");
        chat.key(&attach, true);
        assert!(!chat.editor_open());
        chat.key(&attach, false);
        assert_eq!(chat.context(), crate::keyguide::Context::LocalPath);
        assert!(matches!(chat.key(&key("Enter"), false), Effect::None));
        chat.paste(literal, false);
        let Effect::Submit(_, Job::SelectDraftFile(path)) = chat.key(&key("Enter"), false) else {
            panic!("an explicit confirmation must request local file selection");
        };
        assert_eq!(path.as_os_str().as_encoded_bytes(), literal.as_bytes());
        assert!(!chat.editor_open());
        assert_eq!(chat.current_draft().unwrap().input.value, literal);
    }

    fn draft_file_rows<'a>(chat: &mut Chat, files: impl IntoIterator<Item = (&'a str, &'a str)>) {
        let files = files
            .into_iter()
            .map(|(name, mime)| {
                let mut spool = crate::app::composer_files::Spool::new().unwrap();
                spool.write_chunk(b"draft sample").unwrap();
                spool.finish(name.into(), mime.into()).unwrap()
            })
            .collect();
        let target = chat.draft_target(false).unwrap();
        chat.stage_files(&target, files).unwrap();
    }

    fn file_rows(chat: &mut Chat, names: &[&str]) {
        draft_file_rows(chat, names.iter().map(|&name| (name, "text/plain")));
    }

    #[test]
    fn attachment_selection_scrolls_into_view_and_a_removed_row_retires_its_press() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        file_rows(&mut chat, &["one", "two", "three", "four"]);
        let compact = Size { rows: 5, ..size() };
        let theme = Theme::default();
        paint_thread(&mut chat, compact, &theme);
        assert!(!chat.paint.has_hit(Hit::RemoveFile(3)));
        let previous = alt_key("ArrowUp");
        chat.key(&previous, false);
        paint_thread(&mut chat, compact, &theme);
        assert!(chat.paint.has_hit(Hit::RemoveFile(3)));
        chat.key(&previous, false);
        paint_thread(&mut chat, compact, &theme);
        let rect = chat
            .paint
            .hits
            .iter()
            .find_map(|&(rect, hit)| (hit == Hit::RemoveFile(2)).then_some(rect))
            .expect("selected file must have a remove control");
        assert!(chat.composer_drop_rect().unwrap().contains(rect.x, rect.y));
        chat.update_button_pointer(Some((rect.x, rect.y)));
        assert!(chat.press_button());

        let remove = alt_key("Delete");
        chat.key(&remove, true);
        assert_eq!(chat.active_file_count(), 4);
        chat.key(&remove, false);
        chat.release_button(false);
        let kept = &chat.current_draft().unwrap().files;
        assert!(
            kept.iter()
                .map(|attachment| attachment.file.name())
                .eq(["one", "two", "four"])
        );
    }

    #[test]
    fn cancel_upload_is_available_only_while_a_transfer_can_be_canceled() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        file_rows(&mut chat, &["one", "two"]);
        assert!(matches!(chat.key(&key("Enter"), false), Effect::Submit(..)));
        let theme = Theme::default();
        paint_thread(&mut chat, size(), &theme);
        assert!(chat.paint.has_hit(Hit::CancelUpload));
        assert!(!chat.paint.has_hit(Hit::RemoveFile(0)));
        assert!(chat.composer_drop_rect().is_none());

        chat.key(&alt_key("KeyX"), false);
        paint_thread(&mut chat, size(), &theme);
        assert!(!chat.paint.has_hit(Hit::CancelUpload));
        assert_eq!(chat.active_file_count(), 2);
    }

    #[test]
    fn byte_progress_repaints_only_the_upload_row_until_posting() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        file_rows(&mut chat, &["one", "two"]);
        let bytes = chat.current_draft().unwrap().files[0].file.size();
        let Effect::Submit(_, Job::Upload(job)) = chat.key(&key("Enter"), false) else {
            panic!("send should prepare the attachments before posting");
        };
        let theme = Theme::default();
        paint_thread(&mut chat, size(), &theme);
        chat.set_graphical_inlays(0, &theme);
        let bounds = chat.paint.upload_status.expect("visible transfer status");
        let rows = chat.surface().frame.rows.clone();
        job.prepare_post_with(
            || {},
            |file, _, _, _| {
                if file.name() == "two" {
                    paint_thread(&mut chat, size(), &theme);
                    assert_eq!(chat.paint.inlay_mask, Some(0));
                    assert!(chat.paint.has_hit(Hit::CancelUpload));
                    let y = usize::from(bounds.y);
                    let row = &chat.surface().frame.rows[y];
                    let label: String = row.cells.iter().map(|cell| cell.text.as_str()).collect();
                    assert!(label.contains(&format!("Uploading files · {bytes}/{} B", 2 * bytes)));
                    assert_ne!(row, &rows[y]);
                    assert_eq!(chat.surface().frame.rows[..y], rows[..y]);
                    assert_eq!(chat.surface().frame.rows[y + 1..], rows[y + 1..]);
                }
                Ok(AttachmentId(file.name().into()))
            },
        )
        .unwrap();
        paint_thread(&mut chat, size(), &theme);
        assert!(!chat.paint.has_hit(Hit::CancelUpload));
        assert!(chat.paint.upload_status.is_none());
        let status: String = chat.surface().frame.rows[usize::from(bounds.y)]
            .cells
            .iter()
            .map(|cell| cell.text.as_str())
            .collect();
        assert!(status.contains("Sending…") && !status.contains("Uploading"));
    }

    #[test]
    fn attachment_post_receipt_loss_retries_the_exact_finalized_post_without_uploading() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        let caption = "caption for two files · café\nsecond line";
        let body = format!("{caption}[File 1] [File 2]");
        chat.attachment_span_support = super::super::AttachmentSpanSupport::Supported;
        chat.paste(caption, false);
        file_rows(
            &mut chat,
            &["second alphabetically", "first alphabetically"],
        );
        let Effect::Submit(kind, Job::Upload(job)) = chat.key(&key("Enter"), false) else {
            panic!("send should prepare the attachments before posting");
        };
        let send = chat.track(kind);
        let channel = chat.active.as_ref().unwrap().id.clone();
        let ids = [
            AttachmentId("upload-z".into()),
            AttachmentId("upload-a".into()),
        ];
        let mut uploaded = Vec::new();
        let request = job
            .prepare_post_with(
                || {},
                |file, target, _, _| {
                    assert_eq!(target, &channel);
                    let id = ids[uploaded.len()].clone();
                    uploaded.push(file.name().to_owned());
                    Ok(id)
                },
            )
            .unwrap();
        assert_eq!(uploaded, ["second alphabetically", "first alphabetically"]);
        let ChannelRequest::PostUser { post, .. } = &request else {
            panic!("expected the finalized user post");
        };
        assert!(!post.idempotency_key.is_empty());
        assert_eq!(post.text, body);
        assert_eq!(post.attachments, ids);
        assert_eq!(
            post.attachment_spans
                .iter()
                .map(|span| (
                    &post.text[span.start as usize..span.end as usize],
                    &span.attachment_id
                ))
                .collect::<Vec<_>>(),
            [("[File 1]", &ids[0]), ("[File 2]", &ids[1])]
        );
        let lost = crate::transport::mark_outcome_unknown(anyhow::anyhow!("post receipt lost"));
        assert!(chat.complete(&send, Err(lost)).is_some());
        assert!(chat.has_unknown_send());
        assert!(matches!(chat.key(&key("Enter"), false), Effect::None));
        assert_eq!(chat.current_draft().unwrap().input.value, body);
        assert_eq!(chat.active_file_count(), 2);

        paint_thread(&mut chat, size(), &Theme::default());
        let button = chat
            .paint
            .hits
            .iter()
            .find_map(|&(rect, hit)| (hit == Hit::RetryPost).then_some(rect))
            .expect("unknown outcome offers an exact retry");
        chat.update_button_pointer(Some((button.x, button.y)));
        assert!(chat.press_button());
        let Effect::Submit(kind, Job::Request(retried)) = chat.release_button(false) else {
            panic!("retry must dispatch the post directly without any uploads");
        };
        assert_eq!(retried, request);
        let retry = chat.track(kind);
        assert!(
            chat.complete(
                &retry,
                Ok(Completion::Response(ChannelResponse::Posted {
                    channel_id: Some(channel),
                    message: MessageSummary {
                        id: MessageId("accepted-post".into()),
                        sequence: 1,
                        author: Participant {
                            id: ParticipantId("user".into()),
                            display_name: "User".into(),
                            kind: ParticipantKind::User,
                        },
                        posted_at_ms: 0,
                        intent: PostIntent::Note,
                        mentions: Vec::new(),
                        mention_spans: Vec::new(),
                        coordinator_addressee: None,
                        event: None,
                        reply_to: None,
                        attachments: ids.into(),
                        source: None,
                        role: None,
                    },
                    wake_count: 0,
                    attention: false,
                    reply_ack: None,
                })),
            )
            .is_none()
        );
        assert!(!chat.has_unknown_send());
        assert!(chat.current_draft().is_none());
    }

    fn agent(name: &str) -> ChannelRosterEntry {
        let id = ParticipantId(name.into());
        ChannelRosterEntry {
            participant: Participant {
                id: id.clone(),
                kind: ParticipantKind::Agent,
                display_name: name.into(),
            },
            binding: Some(ChannelMentionBinding {
                participant_id: id,
                launch_id: format!("{name}-launch"),
                binding_generation: 12,
            }),
            role: None,
            model: None,
        }
    }

    fn roster_job(
        chat: &mut Chat,
        channel: Option<&ChannelId>,
        after: Option<&ParticipantId>,
    ) -> String {
        let (
            kind,
            super::super::Job::Request(ChannelRequest::UserRoster {
                channel_id,
                after: cursor,
                ..
            }),
        ) = chat.next_roster_job(false).expect("visible roster read")
        else {
            panic!("expected roster request");
        };
        assert_eq!(channel_id.as_ref(), channel);
        assert_eq!(cursor.as_ref(), after);
        chat.track(kind)
    }

    fn finish_roster(
        chat: &mut Chat,
        key: &str,
        participants: Vec<ChannelRosterEntry>,
        next_after: Option<ParticipantId>,
    ) {
        chat.complete(
            key,
            Ok(Completion::Response(ChannelResponse::UserRoster {
                participants,
                next_after,
            })),
        );
        chat.redraw();
    }

    #[test]
    fn transcript_model_is_historical_while_members_follow_fresh_roster() {
        use bkpr_protocol::{HarnessModel, HarnessModelKind::*};

        let mut chat = Chat::default();
        open_channel(&mut chat, 1);
        let channel = chat.summary().unwrap().id.clone();
        let theme = Theme::default();
        let wide = Size {
            cols: 100,
            rows: 24,
            ..size()
        };
        let narrow = Size { cols: 31, ..wide };
        let mut member = agent("Ada");
        member.model = Some(Arc::new(HarnessModel {
            kind: Selected,
            id: "fixture/automatic".into(),
            provider: None,
            label: Some("Automatic".into()),
        }));
        let mut posted = attachment_post(1, &[]).message;
        posted.message.author = member.participant.clone();
        posted.author_model = Some(Arc::new(HarnessModel {
            kind: LastUsed,
            id: "historical-model".into(),
            provider: None,
            label: Some("以前の試験モデル".into()),
        }));
        posted.text = "Original note".into();
        chat.active.as_mut().unwrap().history.entries =
            VecDeque::from([Entry::new(CopyAction::Save, posted)]);
        let frame_text = |chat: &Chat| {
            let frame = &chat.surface().frame;
            (0..frame.size.rows)
                .map(|y| rect_text(frame, row(0, y, frame.size.cols)))
                .collect::<Vec<_>>()
                .join("\n")
        };

        paint_thread(&mut chat, wide, &theme);
        let key = roster_job(&mut chat, Some(&channel), None);
        finish_roster(&mut chat, &key, vec![member.clone()], None);
        for size in [wide, narrow] {
            paint_thread(&mut chat, size, &theme);
            let text = frame_text(&chat);
            assert!(text.contains("@Ada · 以前"));
            assert!(text.contains("Original note"));
        }
        paint_thread(&mut chat, wide, &theme);
        let text = frame_text(&chat);
        assert!(text.contains("@Ada · 以前の試験モデル"));
        assert!(text.contains("Ada · Automatic"));

        for id in [Some("alternate"), None] {
            member.model = id.map(|id| {
                Arc::new(HarnessModel {
                    kind: Selected,
                    id: id.into(),
                    provider: None,
                    label: None,
                })
            });
            chat.invalidate_roster();
            paint_thread(&mut chat, wide, &theme);
            let key = roster_job(&mut chat, Some(&channel), None);
            finish_roster(&mut chat, &key, vec![member.clone()], None);
            paint_thread(&mut chat, wide, &theme);
            let text = frame_text(&chat);
            assert!(text.contains("@Ada · 以前"));
            assert!(!text.contains("Automatic"));
            assert_eq!(text.contains("Ada · alternate"), id.is_some());
        }
    }

    #[test]
    fn inline_invite_reads_independent_rosters_and_retries_the_failed_page() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        let mut summary = chat.summary().unwrap().clone();
        summary.membership = MembershipMode::Explicit;
        let channel = summary.id.clone();
        chat.upsert(summary);
        let theme = Theme::default();
        let wide = Size {
            cols: 85,
            rows: 24,
            ..size()
        };
        let mut shortcut = key("KeyI");
        shortcut.modifiers = 4;

        chat.set_roles_enabled(false);
        paint_thread(&mut chat, wide, &theme);
        assert!(!chat.paint.has_hit(Hit::Invite));
        assert!(matches!(chat.key(&shortcut, false), Effect::None));
        assert!(!chat.picker_open());

        chat.set_roles_enabled(true);
        paint_thread(&mut chat, wide, &theme);
        let member_key = roster_job(&mut chat, Some(&channel), None);
        assert!(
            chat.next_roster_job(false).is_none(),
            "closed Invite doesn't prefetch workspace"
        );
        assert!(chat.picker_available(false));
        chat.key(&shortcut, false);
        paint_thread(&mut chat, wide, &theme);
        let workspace_key = roster_job(&mut chat, None, None);
        let member = agent("member");
        let candidate = agent("candidate");
        let cursor = member.participant.id.clone();
        finish_roster(
            &mut chat,
            &workspace_key,
            vec![candidate.clone(), member.clone()],
            Some(cursor.clone()),
        );
        finish_roster(&mut chat, &member_key, vec![member], None);
        let failed = roster_job(&mut chat, None, Some(&cursor));
        chat.complete(&failed, Err(anyhow::anyhow!("temporary roster error")));
        chat.redraw();
        paint_thread(&mut chat, wide, &theme);
        assert!(
            chat.next_roster_job(false).is_none(),
            "failure waits for retry"
        );
        assert_eq!(
            chat.active.as_ref().unwrap().members.entries[0]
                .participant
                .id,
            cursor
        );
        assert!(chat.paint.has_hit(Hit::PickerOption(0)));
        assert!(matches!(chat.key(&key("Enter"), false), Effect::None));
        let retry = roster_job(&mut chat, None, Some(&cursor));
        finish_roster(&mut chat, &retry, Vec::new(), None);
        paint_thread(&mut chat, wide, &theme);

        assert!(chat.paint.has_hit(Hit::PickerOption(0)));
        assert!(!chat.paint.has_hit(Hit::PickerOption(1)));
        assert!(matches!(
            chat.key(&key("Enter"), false),
            Effect::Submit(_, super::super::Job::Request(ChannelRequest::InviteUser { channel_id, target }))
                if channel_id == channel && Some(&target) == candidate.binding.as_ref()
        ));
        assert!(!chat.picker_open());
    }

    #[test]
    fn workspace_candidate_read_survives_switching_the_visible_channel() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        chat.set_roles_enabled(true);
        let channel = chat.summary().unwrap().id.clone();
        let theme = Theme::default();
        let narrow = Size {
            cols: 40,
            rows: 12,
            ..size()
        };
        paint_thread(&mut chat, narrow, &theme);
        assert!(chat.next_roster_job(false).is_none());
        chat.select(Chat::vacant_id());
        paint_thread(&mut chat, narrow, &theme);
        assert!(chat.picker_available(false));
        chat.key(&key("Enter"), false);
        paint_thread(&mut chat, narrow, &theme);
        let job = roster_job(&mut chat, None, None);

        chat.select(channel);
        paint_thread(&mut chat, narrow, &theme);
        let chosen = agent("candidate");
        finish_roster(&mut chat, &job, vec![chosen.clone()], None);
        assert!(chat.next_roster_job(false).is_none());

        chat.select(Chat::vacant_id());
        paint_thread(&mut chat, narrow, &theme);
        chat.key(&key("Enter"), false);
        paint_thread(&mut chat, narrow, &theme);
        assert!(chat.next_roster_job(false).is_none());
        let &(rect, _) = chat
            .paint
            .hits
            .iter()
            .find(|(_, hit)| *hit == Hit::PickerOption(0))
            .unwrap();
        chat.update_button_pointer(Some((rect.x, rect.y)));
        assert!(chat.press_button());
        assert!(matches!(
            chat.release_button(false),
            Effect::Submit(_, super::super::Job::Role(bkpr_protocol::roles::RoleRequest::Set { target, .. }))
                if target == chosen.binding
        ));
    }

    #[test]
    fn plain_coordinator_picker_uses_card_contrast_without_moving_choice_hits() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        chat.set_roles_enabled(true);
        chat.select(Chat::vacant_id());
        let mut frontend = AttachmentPaint::new(Size {
            cols: 40,
            rows: 12,
            ..size()
        });
        frontend.graphics.set_enabled(false);
        frontend.paint(&mut chat);
        chat.key(&key("Enter"), false);
        frontend.paint(&mut chat);
        let job = roster_job(&mut chat, None, None);
        finish_roster(&mut chat, &job, vec![agent("candidate")], None);
        frontend.paint(&mut chat);

        let option = |chat: &Chat| {
            chat.paint
                .hits
                .iter()
                .find_map(|&(rect, hit)| (hit == Hit::PickerOption(0)).then_some(rect))
                .unwrap()
        };
        let hit = option(&chat);
        let (outer, frame) = chat.picker_surface().unwrap();
        assert_eq!(frame.rows[0].cells[0].text, " ");
        assert!(frame.placements.is_empty());

        let [list, _, _] = crate::appearance::chat_backgrounds(&frontend.host).unwrap();
        crate::appearance::update_chat_theme(&mut frontend.theme, &frontend.host, Some(list));
        frontend.paint(&mut chat);
        let (chat_outline, frame) = chat.picker_surface().unwrap();
        assert_eq!(frame.rows[0].cells[0].text, "╭");
        assert_eq!(
            frame.rows[0].cells[0].style.background_source,
            frontend.backgrounds[0]
        );
        assert_eq!(chat_outline, outer);
        assert_eq!(option(&chat), hit);

        frontend.theme = Theme::default();
        frontend.paint(&mut chat);
        let (outline, frame) = chat.picker_surface().unwrap();
        assert_eq!(frame.rows[0].cells[0].text, "╭");
        assert_eq!(outline, outer);
        assert_eq!(option(&chat), hit);
    }

    #[test]
    fn only_painted_mention_rows_offer_keyboard_acceptance() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        let active = chat.active.as_mut().unwrap();
        let channel = active.id.clone();
        active.members.entries = ["First", "Second"]
            .into_iter()
            .map(|name| ChannelRosterEntry {
                participant: Participant {
                    id: ParticipantId(name.into()),
                    kind: ParticipantKind::Agent,
                    display_name: name.into(),
                },
                binding: Some(ChannelMentionBinding {
                    participant_id: ParticipantId(name.into()),
                    launch_id: name.into(),
                    binding_generation: 1,
                }),
                role: None,
                model: None,
            })
            .collect();
        active.members.ready = true;
        assert!(
            chat.drafts
                .entry(channel.clone())
                .or_default()
                .insert("@", true)
        );
        let theme = Theme::default();
        let tiny = Size {
            cols: 40,
            rows: 2,
            ..size()
        };
        paint_thread(&mut chat, tiny, &theme);
        assert!(matches!(chat.key(&key("Enter"), false), Effect::None));
        assert_eq!(chat.drafts[&channel].input.value, "@");
        assert!(chat.drafts[&channel].completion.is_some());

        let short = Size { rows: 3, ..tiny };
        paint_thread(&mut chat, short, &theme);
        chat.key(&key("ArrowDown"), false);
        paint_thread(&mut chat, short, &theme);
        assert!(
            chat.decoration_cutouts()
                .any(|rect| chat.paint.hit(rect.x, rect.y) == Some(Hit::Mention(1)))
        );
        chat.key(&key("Enter"), false);
        assert_eq!(chat.drafts[&channel].input.value, "@Second ");
    }

    #[test]
    fn an_open_thread_shows_a_stopped_catalog_alongside_its_history_error() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        chat.active.as_mut().unwrap().history.error = Some("History unavailable".into());
        chat.catalog_error(&anyhow::anyhow!("stream closed"));
        paint_thread(&mut chat, size(), &Theme::default());
        let frame = &chat.surface().frame;
        for label in [
            "Channel catalog stopped · stream closed",
            "History unavailable",
        ] {
            assert!(frame.rows.iter().any(|row| {
                row.cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>()
                    .contains(label)
            }));
        }
        assert!(frame.cursor.visible);
    }

    #[test]
    fn same_height_typing_retains_thread_paint_but_a_new_line_reflows_it() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        let theme = Theme::default();
        paint_thread(&mut chat, size(), &theme);
        let area = chat.paint.history;
        let old_cursor = &chat.surface().frame.cursor;
        let (x, y) = (old_cursor.x, old_cursor.y);
        chat.set_graphical_inlays(0, &theme);

        let mut event = key("KeyE");
        event.text = "é".into();
        chat.key(&event, false);
        paint_thread(&mut chat, size(), &theme);
        let frame = &chat.surface().frame;
        assert_eq!(frame.rows[usize::from(y)].cells[usize::from(x)].text, "é");
        assert_eq!(frame.cursor.x, x + 1);
        assert_eq!(chat.paint.inlay_mask, Some(0));
        assert_eq!(chat.paint.history, area);

        chat.draft().unwrap().insert("\n", false);
        chat.redraw_composer();
        paint_thread(&mut chat, size(), &theme);
        assert_eq!(chat.paint.history.height + 1, area.height);
    }

    fn pointer(
        app: &mut App,
        size: Size,
        hits: &HitMap,
        (x, y): (u16, u16),
        code: u8,
        event: char,
    ) {
        let bytes = format!("\x1b[<{code};{};{}{event}", x + 1, y + 1);
        let parts = ReplyDemux::default().feed(bytes.as_bytes());
        for event in decode_input(&mut InputParser::new(), parts, false) {
            let ClientEvent::Mouse {
                event,
                button,
                action,
            } = event
            else {
                panic!("expected SGR mouse event");
            };
            app.mouse(event, Some((button, action)), size, &[], &[], hits)
                .unwrap();
        }
    }

    #[test]
    fn exact_mentions_keep_identity_across_markdown_reflow_without_changing_text() {
        let first = Participant {
            id: ParticipantId("agent-one".into()),
            kind: ParticipantKind::Agent,
            display_name: "Équipe 界".into(),
        };
        let second = (0..32)
            .map(|index| Participant {
                id: ParticipantId(format!("other-{index}")),
                ..first.clone()
            })
            .find(|participant| sender_role(participant) != sender_role(&first))
            .unwrap();
        let text = "例 @Équipe 界 **@Équipe 界** `@Équipe 界` @Équipe 界";
        let marked = text
            .match_indices("@Équipe 界")
            .zip([&first, &second, &first])
            .map(|((start, label), participant)| ChannelResolvedMentionSpan {
                start: start as u32,
                end: (start + label.len()) as u32,
                participant: participant.clone(),
            })
            .collect::<Vec<_>>();
        let document = markdown::Document::parse(text);
        for width in [8, 80] {
            let mut colored = [String::new(), String::new()];
            let mut layout = markdown::Layout::default();
            document.layout(width, &mut layout);
            for index in 0..layout.len() {
                let row = document.row(&layout, index).unwrap();
                let original: String = row.runs().map(|run| run.text).collect();
                let mut painted = String::new();
                let row = document.row(&layout, index).unwrap();
                for run in row.runs() {
                    let style = run.style;
                    mention_runs(run, &marked, |text, role| {
                        painted.push_str(text);
                        if let Some(role) = role {
                            assert!(!style.inline_code);
                            assert_eq!(style.bold, role == sender_role(&second));
                            colored[usize::from(role == sender_role(&second))].push_str(text);
                        }
                    });
                }
                assert_eq!(painted, original);
            }
            let token = if width == 8 {
                "@Équipe界"
            } else {
                "@Équipe 界"
            };
            assert_eq!(colored, [token, token]);
        }
    }

    #[test]
    fn historical_coordinator_addressee_paints_with_or_without_a_body_mention() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 2);
        let coordinator = Participant {
            id: ParticipantId("opaque-holder-id".into()),
            kind: ParticipantKind::Agent,
            display_name: "Historical coordinator".into(),
        };
        let mention_text = "@coordinator";
        let entry = |sequence, text: &str, mention_spans| {
            Entry::new(
                CopyAction::Save,
                ChannelMessage {
                    attachment_spans: Vec::new(),
                    message: MessageSummary {
                        id: MessageId(format!("message-{sequence}")),
                        sequence,
                        author: Participant {
                            id: ParticipantId("user".into()),
                            kind: ParticipantKind::User,
                            display_name: "User".into(),
                        },
                        posted_at_ms: 0,
                        intent: PostIntent::Note,
                        mentions: vec![coordinator.id.clone()],
                        mention_spans,
                        coordinator_addressee: Some(coordinator.clone()),
                        event: None,
                        reply_to: None,
                        attachments: Vec::new(),
                        source: None,
                        role: None,
                    },
                    text: text.into(),
                    attachments: Vec::new(),
                    current_delegation: None,
                    author_harness: None,
                    author_model: None,
                    question_form: None,
                    question_answer: None,
                },
            )
        };
        let active = chat.active.as_mut().unwrap();
        let mut replacement = agent("New coordinator");
        replacement.role = Some(bkpr_protocol::roles::RoleAttribution {
            role: bkpr_protocol::roles::WorkspaceRole::Coordinator,
            grant_id: bkpr_protocol::roles::RoleGrantId("new-tenure".into()),
        });
        active.members.entries = vec![replacement];
        active.members.ready = true;
        active.history.loaded = true;
        active.history.entries = [
            entry(1, "Implicit target", vec![]),
            entry(
                2,
                "@coordinator Explicit target",
                vec![ChannelResolvedMentionSpan {
                    start: 0,
                    end: mention_text.len() as u32,
                    participant: coordinator.clone(),
                }],
            ),
        ]
        .into();
        paint_thread(
            &mut chat,
            Size {
                cols: 140,
                ..size()
            },
            &Theme::default(),
        );
        let history = chat.paint.history;
        let (_, gutter) = history_columns(history.width);
        let left = usize::from(history.x + gutter);
        let right = usize::from(history.x + history.width);
        let rows: Vec<String> = chat
            .surface()
            .frame
            .rows
            .iter()
            .map(|row| {
                row.cells[left..right]
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect()
            })
            .collect();
        let mut addressed = rows
            .windows(2)
            .filter(|pair| pair[0].contains("@ Addressed: @coordinator (Historical coordinator)"))
            .map(|pair| pair[1].trim());
        assert_eq!(addressed.next(), Some("Implicit target"));
        assert_eq!(addressed.next(), Some("@coordinator Explicit target"));
        assert_eq!(addressed.next(), None);
    }

    #[test]
    fn addressed_member_who_never_posted_is_named_from_the_channel_roster() {
        let compact = Size { cols: 36, ..size() };
        for screen in [
            compact,
            Size {
                cols: 140,
                ..size()
            },
        ] {
            let mut chat = Chat::default();
            open_channel(&mut chat, 1);
            let channel = ChannelId("fixture-channel".into());
            let mut entry = attachment_post(1, &[]);
            entry.message.message.mentions = vec![ParticipantId("quiet-id".into())];
            let active = chat.active.as_mut().unwrap();
            active.history.loaded = true;
            active.history.entries = [entry].into();
            // A name known only outside this channel must not appear in it.
            let mut quiet = agent("quiet-id");
            quiet.participant.display_name = "Outsider".into();
            chat.candidates.entries = vec![quiet.clone()];
            chat.candidates.ready = true;
            let paint = |chat: &mut Chat| {
                paint_thread(chat, screen, &Theme::default());
                let rows = &chat.surface().frame.rows;
                rows.iter()
                    .map(|row| row.cells.iter().map(|cell| cell.text.as_str()).collect())
                    .find(|row: &String| row.contains("@ Addressed: "))
                    .unwrap()
            };
            assert!(paint(&mut chat).contains("@ Addressed: quiet-id"));
            assert_eq!(chat.paint.member_page_rows() == 0, screen == compact);

            let key = roster_job(&mut chat, Some(&channel), None);
            quiet.participant.display_name = "Quiet agent".into();
            finish_roster(&mut chat, &key, vec![quiet], None);
            assert!(paint(&mut chat).contains("@ Addressed: Quiet agent"));

            // A former member keeps the raw ID and isn't looked up again.
            chat.invalidate_roster();
            paint(&mut chat);
            let key = roster_job(&mut chat, Some(&channel), None);
            finish_roster(&mut chat, &key, Vec::new(), None);
            assert!(paint(&mut chat).contains("@ Addressed: quiet-id"));
            assert!(chat.next_roster_job(false).is_none());
        }
    }

    #[test]
    fn composer_buttons_are_side_by_side_on_one_line_and_aligned_when_stacked() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        let theme = Theme::default();
        let screen = size();
        paint_thread(&mut chat, screen, &theme);
        let composer = chat.paint.composer.unwrap();
        assert_eq!(composer.rows, 1);
        let area = composer.area;
        let attach = hit_rect(&chat, Hit::Attach).expect("attach button");
        let send = hit_rect(&chat, Hit::Send).expect("send button");
        assert_eq!(attach.y, area.y);
        assert_eq!(send.y, area.y);
        assert!(attach.x < send.x);
        assert_eq!(send.x, attach.x + attach.width + 1);
        assert_eq!(send.x + send.width + 1, area.x + area.width);
        assert_eq!(attach.x, composer.input.x + composer.input.width + 1);
        paint_plain_buttons(&mut chat, &theme);
        let frame = &chat.surface().frame;
        let attach_label = rect_text(frame, attach);
        let send_label = rect_text(frame, send);
        assert!(attach_label.contains('\u{f0c6}') && attach_label.contains("Attach"));
        assert!(send_label.contains('\u{f1d8}') && send_label.contains("Send"));

        chat.paste("first line\nsecond line", false);
        chat.redraw();
        paint_thread(&mut chat, screen, &theme);
        let composer = chat.paint.composer.unwrap();
        assert_eq!(composer.rows, 2);
        let area = composer.area;
        let attach = hit_rect(&chat, Hit::Attach).expect("attach button");
        let send = hit_rect(&chat, Hit::Send).expect("send button");
        assert_eq!(attach.y, area.y);
        assert_eq!(send.y, attach.y + 1);
        assert_eq!(attach.x, send.x);
        assert_eq!(attach.width, send.width);
        assert_eq!(
            send.y + send.height,
            composer.input.y + composer.input.height
        );
        assert_eq!(send.x + send.width + 1, area.x + area.width);
        paint_plain_buttons(&mut chat, &theme);
        let frame = &chat.surface().frame;
        assert!(rect_text(frame, attach).contains('\u{f0c6}'));
        assert!(rect_text(frame, send).contains('\u{f1d8}'));

        {
            let draft = chat.draft().unwrap();
            draft.edit(bkpr_tui_framework::EditAction::Clear);
            draft.insert("short", false);
        }
        chat.redraw_composer();
        paint_thread(&mut chat, screen, &theme);
        let composer = chat.paint.composer.unwrap();
        assert_eq!(composer.rows, 1);
        let attach = hit_rect(&chat, Hit::Attach).expect("attach button");
        let send = hit_rect(&chat, Hit::Send).expect("send button");
        assert_eq!(attach.y, send.y);
        assert!(attach.x < send.x);
    }

    #[test]
    fn composer_grows_to_ten_rows_scrolls_with_a_scrollbar_and_keeps_the_caret_visible() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        let theme = Theme::default();
        let screen = size();
        chat.paste("0\n1\n2\n3\n4\n5\n6\n7", false);
        chat.redraw();
        paint_thread(&mut chat, screen, &theme);
        let composer = chat.paint.composer.unwrap();
        assert_eq!(composer.rows, 8);
        assert!(!composer.scrollbar);

        chat.paste("\n8\n9", false);
        chat.redraw_composer();
        paint_thread(&mut chat, screen, &theme);
        let composer = chat.paint.composer.unwrap();
        assert_eq!(composer.rows, MAX_COMPOSER_ROWS);
        assert!(!composer.scrollbar);

        chat.paste("\n10\n11", false);
        chat.redraw_composer();
        paint_thread(&mut chat, screen, &theme);
        let composer = chat.paint.composer.unwrap();
        assert_eq!(composer.rows, MAX_COMPOSER_ROWS);
        assert!(composer.scrollbar);
        let input = composer.input;
        let track = input.x + input.width - 1;
        let glyphs = |chat: &Chat, input: Rect| -> String {
            (input.y..input.y + input.height)
                .map(|y| {
                    chat.surface().frame.rows[usize::from(y)].cells[usize::from(track)]
                        .text
                        .as_str()
                })
                .collect()
        };
        let initial = glyphs(&chat, input);
        assert!(initial.contains('┃'));
        assert!(initial.contains('│'));
        let cursor = &chat.surface().frame.cursor;
        assert!(cursor.visible);
        assert!((input.y..input.y + input.height).contains(&cursor.y));
        assert!(cursor.x < track);

        for _ in 0..4 {
            assert!(matches!(chat.key(&key("ArrowUp"), false), Effect::None));
        }
        paint_thread(&mut chat, screen, &theme);
        let composer = chat.paint.composer.unwrap();
        assert_eq!(composer.rows, MAX_COMPOSER_ROWS);
        let moved = glyphs(&chat, composer.input);
        assert_ne!(moved, initial);
        let cursor = &chat.surface().frame.cursor;
        assert!(cursor.visible);
        assert!((composer.input.y..composer.input.y + composer.input.height).contains(&cursor.y));
    }

    #[test]
    fn composer_wide_chevron_moves_with_the_first_line_as_the_box_grows() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        let theme = Theme::default();
        let screen = size();
        paint_thread(&mut chat, screen, &theme);
        let first = chat.paint.composer.unwrap();
        assert_eq!(text_width(first.prompt), 2);
        let frame = &chat.surface().frame;
        let prompt = &frame.rows[usize::from(first.input.y)].cells[usize::from(first.input.x)];
        assert_eq!(prompt.text, COMPOSER_PROMPT);
        assert_eq!(prompt.width, 2);
        assert_eq!(
            frame.rows[usize::from(first.input.y)].cells[usize::from(first.input.x + 1)].width,
            0
        );
        assert_eq!(frame.cursor.x, first.input.x + 3);
        assert_eq!(frame.cursor.y, first.input.y);

        chat.paste("one\ntwo\nthree\nfour", false);
        chat.redraw();
        paint_thread(&mut chat, screen, &theme);
        let grown = chat.paint.composer.unwrap();
        assert_eq!(grown.rows, 4);
        assert!(grown.input.y < first.input.y);
        let frame = &chat.surface().frame;
        let prompt = &frame.rows[usize::from(grown.input.y)].cells[usize::from(grown.input.x)];
        assert_eq!(prompt.text, COMPOSER_PROMPT);
        assert_eq!(prompt.width, 2);
        assert_eq!(frame.cursor.y, grown.input.y + 3);
    }

    #[test]
    fn composer_send_button_submits_and_respects_empty_and_read_only_states() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        chat.paste("hello", false);
        chat.redraw();
        let theme = Theme::default();
        paint_thread(&mut chat, size(), &theme);
        let send = hit_rect(&chat, Hit::Send).expect("send button");
        chat.update_button_pointer(Some((send.x, send.y)));
        assert!(chat.press_button());
        let Effect::Submit(_, Job::Request(ChannelRequest::PostUser { post, .. })) =
            chat.release_button(false)
        else {
            panic!("send button must submit the draft");
        };
        assert_eq!(post.text, "hello");

        let mut empty = Chat::default();
        open_channel(&mut empty, 0);
        paint_thread(&mut empty, size(), &theme);
        let send = hit_rect(&empty, Hit::Send).expect("send button");
        empty.update_button_pointer(Some((send.x, send.y)));
        assert!(empty.press_button());
        assert!(matches!(empty.release_button(false), Effect::None));
        assert_eq!(
            empty.current_draft().unwrap().error.as_deref(),
            Some("Write a message or attach a file first")
        );

        let mut read_only = Chat::default();
        open_channel(&mut read_only, 0);
        let screen = size();
        read_only.paint(
            Rect {
                width: screen.cols,
                height: screen.rows,
                ..Rect::default()
            },
            screen,
            &theme,
            true,
            false,
            true,
            BACKGROUNDS,
        );
        assert!(read_only.paint.composer.is_none());
        assert!(!read_only.paint.has_hit(Hit::Attach));
        assert!(!read_only.paint.has_hit(Hit::Send));
    }

    #[test]
    fn invite_fences_a_painted_attachment_send_before_support_resolves() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        chat.attachment_span_support = super::super::AttachmentSpanSupport::Unknown;
        let mut summary = chat.summary().unwrap().clone();
        summary.membership = MembershipMode::Explicit;
        chat.upsert(summary);
        chat.set_roles_enabled(true);
        file_rows(&mut chat, &["notes.txt"]);
        let theme = Theme::default();
        let screen = Size { cols: 85, ..size() };
        paint_thread(&mut chat, screen, &theme);
        let send = hit_rect(&chat, Hit::Send).expect("painted Send");
        chat.key(&alt_key("KeyI"), false);
        assert!(chat.picker_open());

        // Invite has changed input ownership, even before the old Send cells
        // have been replaced by a frame without a Send button.
        chat.update_button_pointer(Some((send.x, send.y)));
        assert!(chat.press_button());
        assert!(matches!(chat.release_button(false), Effect::None));
        assert!(chat.waiting_attachment_send.is_none());

        chat.key(&key("Escape"), false);
        paint_thread(&mut chat, screen, &theme);
        let send = hit_rect(&chat, Hit::Send).expect("Send after closing Invite");
        chat.update_button_pointer(Some((send.x, send.y)));
        assert!(chat.press_button());
        assert!(matches!(
            chat.release_button(false),
            Effect::Submit(JobKind::AttachmentSupport, Job::AttachmentSupport(_))
        ));
    }

    #[test]
    fn composer_fast_path_drops_the_scrollbar_when_unreserved_width_fits() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        let theme = Theme::default();
        let screen = size();
        chat.paste("first\nsecond", false);
        chat.redraw();
        paint_thread(&mut chat, screen, &theme);
        let wrap = usize::from(chat.paint.composer_width());
        assert!(wrap > 10);
        {
            let draft = chat.draft().unwrap();
            draft.edit(bkpr_tui_framework::EditAction::Clear);
            draft.insert(&"x".repeat(10 * wrap + 1), false);
        }
        chat.redraw_composer();
        paint_thread(&mut chat, screen, &theme);
        let composer = chat.paint.composer.unwrap();
        assert_eq!(composer.rows, MAX_COMPOSER_ROWS);
        assert!(composer.scrollbar);
        assert_eq!(usize::from(chat.paint.composer_width()), wrap - 1);

        chat.draft()
            .unwrap()
            .edit(bkpr_tui_framework::EditAction::Backspace);
        chat.redraw_composer();
        paint_thread(&mut chat, screen, &theme);
        let composer = chat.paint.composer.unwrap();
        assert_eq!(composer.rows, MAX_COMPOSER_ROWS);
        assert!(!composer.scrollbar);
        assert_eq!(usize::from(chat.paint.composer_width()), wrap);
        let input = composer.input;
        assert!(
            chat.surface().frame.rows[usize::from(input.y)].cells
                [usize::from(input.x)..usize::from(input.x + input.width)]
                .iter()
                .any(|cell| cell.text == "x")
        );
    }

    #[test]
    fn narrow_overflowing_composer_keeps_wide_glyphs_visible() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        let theme = Theme::default();
        let screen = Size {
            cols: 36,
            rows: 18,
            ..size()
        };
        chat.paste(&"界".repeat(45), false);
        chat.redraw();
        paint_thread(&mut chat, screen, &theme);
        let composer = chat.paint.composer.unwrap();
        assert_eq!(composer.rows, MAX_COMPOSER_ROWS);
        assert!(composer.scrollbar);
        let input = composer.input;
        assert!(
            (input.y..input.y + input.height).any(|y| {
                chat.surface().frame.rows[usize::from(y)].cells
                    [usize::from(input.x)..usize::from(input.x + input.width)]
                    .iter()
                    .any(|cell| cell.text == "界")
            }),
            "wide glyphs disappeared in the narrow scrollable composer"
        );
    }

    #[test]
    fn composer_completion_reserves_room_and_hides_send_until_resolved() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        let theme = Theme::default();
        let screen = Size {
            cols: 80,
            rows: 14,
            ..size()
        };
        chat.paste("0\n1\n2\n3\n4\n5\n6\n7\n8\n", false);
        chat.active.as_mut().unwrap().members.ready = true;
        chat.draft().unwrap().insert("@", true);
        chat.redraw_composer();
        paint_thread(&mut chat, screen, &theme);
        assert!(chat.current_draft().unwrap().completion.is_some());
        let composer = chat.paint.composer.unwrap();
        assert_eq!(composer.rows, 9);
        assert!(chat.paint.mention_visible);
        assert!(!chat.paint.has_hit(Hit::Send));
        let frame = &chat.surface().frame;
        assert!(frame.rows.iter().any(|row| {
            row.cells
                .iter()
                .map(|cell| cell.text.as_str())
                .collect::<String>()
                .contains("No matching eligible agents")
        }));

        chat.key(&key("Escape"), false);
        paint_thread(&mut chat, screen, &theme);
        assert_eq!(chat.paint.composer.unwrap().rows, MAX_COMPOSER_ROWS);
        assert!(chat.paint.has_hit(Hit::Send));
    }

    #[test]
    fn narrow_composer_keeps_a_whole_attachment_caption_and_a_send_action() {
        for cols in [36, 37] {
            let mut chat = Chat::default();
            open_channel(&mut chat, 0);
            chat.paste("prefix ", false);
            file_rows(&mut chat, &["notes.txt"]);
            let theme = Theme::default();
            paint_thread(&mut chat, Size { cols, ..size() }, &theme);
            paint_plain_buttons(&mut chat, &theme);
            assert!(chat.paint.has_hit(Hit::Send));
            assert!(chat.surface().frame.rows.iter().any(|row| {
                row.cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>()
                    .contains("[File 1]")
            }));
        }
    }

    #[test]
    fn a_24_column_composer_reclaims_prompt_room_before_abbreviating_an_image() {
        let screen = Size {
            cols: 24,
            rows: 18,
            ..size()
        };
        let theme = Theme::default();
        for (sidebar, caption) in [(12, "[I1]"), (11, "[Image 1]"), (10, "[Image 1]")] {
            let (mut app, _) = fixture();
            app.state.sidebar.preferred_columns = Some(sidebar);
            open_channel(&mut app.chat, 0);
            app.chat.paste("abc", false);
            draft_file_rows(&mut app.chat, [("diagram.png", "image/png")]);
            let outer = app.chat_content(app.screen_geometry(screen).1);
            app.chat
                .paint(outer, screen, &theme, false, false, true, BACKGROUNDS);
            paint_plain_buttons(&mut app.chat, &theme);
            let input = app.chat.paint.composer.unwrap().input;
            assert!((input.y..input.y + input.height).any(|y| {
                rect_text(&app.chat.surface().frame, row(input.x, y, input.width)).contains(caption)
            }));
            assert_eq!(
                app.chat.current_draft().unwrap().input.value,
                "abc[Image 1]"
            );
            app.chat.key(&key("ArrowLeft"), false);
            assert_eq!(app.chat.current_draft().unwrap().input.cursor, "abc".len());
            app.chat.key(&key("ArrowRight"), false);
            app.chat.key(&key("Backspace"), false);
            assert_eq!(app.chat.current_draft().unwrap().input.value, "abc");
            assert_eq!(app.chat.active_file_count(), 0);
        }
    }

    #[test]
    fn compact_image_composer_keeps_a_real_caret_and_scrolls_without_a_track() {
        let screen = Size {
            cols: 24,
            rows: 18,
            ..size()
        };
        let theme = Theme::default();
        let (mut app, _) = fixture();
        app.state.sidebar.preferred_columns = Some(12);
        open_channel(&mut app.chat, 0);
        app.chat.paste(&"line\n".repeat(12), false);
        draft_file_rows(&mut app.chat, [("diagram.png", "image/png")]);
        app.chat.paste("\n界界", false);
        let outer = app.chat_content(app.screen_geometry(screen).1);
        let repaint = |chat: &mut Chat| {
            chat.paint(outer, screen, &theme, false, false, true, BACKGROUNDS);
        };
        repaint(&mut app.chat);
        let composer = app.chat.paint.composer.unwrap();
        assert!(!composer.scrollbar);
        let input = composer.input;
        let frame = &app.chat.surface().frame;
        assert!(frame.cursor.visible && input.contains(frame.cursor.x, frame.cursor.y));
        assert_eq!(
            rect_text(frame, row(input.x, frame.cursor.y, input.width)).trim_end(),
            "界界"
        );
        assert_ne!(
            frame.rows[usize::from(frame.cursor.y)].cells[usize::from(frame.cursor.x)].width,
            0
        );
        assert!(
            (input.y..input.y + input.height)
                .any(|y| { rect_text(frame, row(input.x, y, input.width)).contains("[I1]") })
        );
        assert!(app.chat.composer_wheel(
            input.x,
            input.y,
            bkpr_protocol::MouseButton::WheelUp,
            false
        ));
        repaint(&mut app.chat);
        let frame = &app.chat.surface().frame;
        assert!(frame.cursor.visible);
        assert!(
            (input.y..input.y + input.height)
                .all(|y| { !rect_text(frame, row(input.x, y, input.width)).contains("界界") })
        );
    }

    #[test]
    fn narrow_reply_prompt_survives_when_buttons_do_not_fit() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        chat.paste("reply", false);
        chat.draft().unwrap().reply_to = Some(MessageId("target".into()));
        let theme = Theme::default();
        let screen = Size {
            cols: 28,
            rows: 18,
            ..size()
        };
        chat.redraw();
        paint_thread(&mut chat, screen, &theme);
        let composer = chat.paint.composer.unwrap();
        assert_eq!(composer.prompt, COMPOSER_REPLY_PROMPT);
        assert_eq!(composer.controls.iter().flatten().count(), 0);
        assert!(composer.fallback_layout);
    }

    #[test]
    fn narrow_wide_glyph_composer_keeps_a_real_caret_cell() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        let theme = Theme::default();
        let screen = Size {
            cols: 9,
            rows: 18,
            ..size()
        };
        chat.paste(&"界".repeat(11), false);
        chat.redraw();
        paint_thread(&mut chat, screen, &theme);
        let composer = chat.paint.composer.unwrap();
        let frame = &chat.surface().frame;
        assert!(frame.cursor.visible);
        let cell = &frame.rows[usize::from(frame.cursor.y)].cells[usize::from(frame.cursor.x)];
        assert_ne!(
            cell.width, 0,
            "the caret cannot land on a wide glyph continuation cell"
        );
        let input = composer.input;
        assert!(
            (input.y..input.y + input.height).any(|y| {
                frame.rows[usize::from(y)].cells
                    [usize::from(input.x)..usize::from(input.x + input.width)]
                    .iter()
                    .any(|cell| cell.text == "界")
            }),
            "wide glyphs disappeared in the narrow scrollable composer"
        );
    }

    #[test]
    fn composer_wheel_scrolls_the_viewport_while_the_caret_stays_visible() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        chat.paste("0\n1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11", false);
        chat.draft().unwrap().input.cursor = "0\n".len();
        let theme = Theme::default();
        let screen = size();
        chat.redraw();
        paint_thread(&mut chat, screen, &theme);
        let composer = chat.paint.composer.unwrap();
        assert_eq!(composer.rows, MAX_COMPOSER_ROWS);
        assert!(composer.scrollbar);
        let point = (composer.input.x, composer.input.y);
        assert!(chat.composer_wheel(
            point.0,
            point.1,
            bkpr_protocol::MouseButton::WheelDown,
            false
        ));
        assert_eq!(chat.draft().unwrap().scroll, 1);
        assert_eq!(chat.draft().unwrap().input.cursor, "0\n".len());
        paint_thread(&mut chat, screen, &theme);
        let row = &chat.surface().frame.rows[usize::from(composer.input.y)];
        let visible: String = row.cells
            [usize::from(composer.input.x)..usize::from(composer.input.x + composer.input.width)]
            .iter()
            .map(|cell| cell.text.as_str())
            .collect();
        assert!(visible.contains('1') && !visible.contains('0'));

        assert!(chat.composer_wheel(
            point.0,
            point.1,
            bkpr_protocol::MouseButton::WheelDown,
            false
        ));
        assert_eq!(chat.draft().unwrap().scroll, 2);
        assert_eq!(chat.draft().unwrap().input.cursor, "0\n1\n".len());
        assert!(chat.composer_wheel(
            point.0,
            point.1,
            bkpr_protocol::MouseButton::WheelDown,
            false
        ));
        assert_eq!(chat.draft().unwrap().scroll, 2);
        assert_eq!(chat.draft().unwrap().input.cursor, "0\n1\n".len());
    }

    #[test]
    fn composer_fallback_controls_return_when_editing_frees_space() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        let theme = Theme::default();
        let screen = Size {
            cols: 32,
            rows: 18,
            ..size()
        };
        chat.paste(&format!("{}abc", "ab\n".repeat(9)), false);
        chat.redraw();
        paint_thread(&mut chat, screen, &theme);
        assert!(chat.paint.has_hit(Hit::Send));
        assert!(!chat.paint.has_hit(Hit::Attach));

        chat.draft()
            .unwrap()
            .edit(bkpr_tui_framework::EditAction::Backspace);
        chat.redraw_composer();
        paint_thread(&mut chat, screen, &theme);
        assert!(chat.paint.has_hit(Hit::Attach));
        assert!(chat.paint.has_hit(Hit::Send));
        let composer = chat.paint.composer.unwrap();
        assert_eq!(composer.rows, MAX_COMPOSER_ROWS);
        assert!(!composer.fallback_layout);
    }

    #[test]
    fn submitting_cancels_a_held_send_press() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        chat.paste("first", false);
        chat.redraw();
        let theme = Theme::default();
        let screen = size();
        paint_thread(&mut chat, screen, &theme);
        let send = hit_rect(&chat, Hit::Send).expect("send button");
        chat.update_button_pointer(Some((send.x, send.y)));
        assert!(chat.press_button());
        let Effect::Submit(_, Job::Request(ChannelRequest::PostUser { .. })) =
            chat.key(&key("Enter"), false)
        else {
            panic!("enter must submit");
        };
        chat.sends.clear();
        chat.drafts.clear();
        chat.paste("second", false);
        chat.redraw();
        paint_thread(&mut chat, screen, &theme);
        let send = hit_rect(&chat, Hit::Send).expect("replacement send button");
        chat.update_button_pointer(Some((send.x, send.y)));
        assert!(matches!(chat.release_button(false), Effect::None));
    }

    #[test]
    fn three_aligned_channel_cards_keep_controls_reachable() {
        let mut chat = Chat::default();
        open_channel(&mut chat, 0);
        let theme = Theme::default();
        let wide = size();
        let area = |size: Size| Rect {
            x: 0,
            y: 0,
            width: size.cols,
            height: size.rows,
        };
        chat.paint(area(wide), wide, &theme, false, false, true, BACKGROUNDS);
        let &[
            (members, _, None),
            (list, list_body, None),
            (thread, thread_body, None),
            (composer, composer_body, Some(6)),
        ] = chat.inlays()
        else {
            panic!("expected neutral list and thread cards plus an accented composer");
        };
        assert_eq!(members.x, list.x);
        assert!(members.y >= list.y + list.height - 1);
        assert_eq!(
            chat.paint.history,
            crate::controller::padded_content(thread, crate::appearance::FANCY_PANE_PADDING)
        );
        chat.active.as_mut().unwrap().history.loaded = true;
        chat.redraw();
        chat.paint(area(wide), wide, &theme, false, false, true, BACKGROUNDS);
        let label = "No messages yet";
        let centered_x = thread_body.x + (thread_body.width - text_width(label) as u16) / 2;
        let centered_y = thread_body.y + (thread_body.height - 1) / 2;
        let frame = &chat.surface().frame;
        assert_eq!(
            frame.rows[usize::from(centered_y)].cells
                [usize::from(centered_x)..usize::from(centered_x) + label.len()]
                .iter()
                .map(|cell| cell.text.as_str())
                .collect::<String>(),
            label
        );
        assert_eq!(
            frame.rows[usize::from(composer_body.y)].cells[usize::from(composer_body.x + 1)].text,
            COMPOSER_PROMPT
        );
        assert_eq!(
            frame.rows[usize::from(composer_body.y)].cells[usize::from(composer_body.x + 2)].width,
            0
        );
        assert_eq!(frame.cursor.x, composer_body.x + 4);
        assert!(matches!(
            chat.paint.hit(frame.cursor.x, frame.cursor.y),
            Some(Hit::Composer)
        ));
        assert_eq!(list.y, thread.y);
        assert_eq!((composer.x, composer.width), (thread.x, thread.width));
        assert_eq!(composer.y + 1, thread.y + thread.height);
        assert_eq!(thread.x + 1, list.x + list.width);
        assert_eq!(composer.y + composer.height, members.y + members.height);
        chat.set_graphical_inlays(0, &theme);
        assert_eq!(
            chat.surface().frame.rows[usize::from(composer.y)].cells[usize::from(thread.x)].text,
            "├"
        );
        let frame = &chat.surface().frame;
        for (body, background) in [
            (list_body, BACKGROUNDS[0]),
            (thread_body, BACKGROUNDS[0]),
            (composer_body, BACKGROUNDS[1]),
        ] {
            assert_eq!(
                frame.rows[usize::from(body.y)].cells[usize::from(body.x)]
                    .style
                    .background_source,
                background
            );
        }
        let has_action = |chat: &Chat, predicate: fn(Hit) -> bool| {
            chat.paint.hits.iter().any(|(rect, hit)| {
                predicate(*hit) && chat.paint.hit(rect.x, rect.y).is_some_and(predicate)
            })
        };
        for (hit, y) in [
            (Hit::Create, list_body.y + 5),
            (Hit::Manage, list_body.y + list_body.height - 1),
        ] {
            let button = row(list_body.x, y, list_body.width).inset_horizontal(1);
            assert_eq!(chat.paint.button_at((button.x, y)), Some((button, hit)));
            assert_eq!(
                chat.paint.button_at((button.x + button.width - 1, y)),
                Some((button, hit))
            );
            assert_eq!(chat.paint.button_at((list_body.x, y)), None);
            assert_eq!(
                chat.paint.button_at((list_body.x + list_body.width - 1, y)),
                None
            );
        }
        assert!(matches!(
            chat.paint.hit(list_body.x, list_body.y + 1),
            Some(Hit::List)
        ));
        assert!(matches!(
            chat.paint.hit(list_body.x, list_body.y + 2),
            Some(Hit::Channel(0))
        ));
        assert!(matches!(
            chat.paint.hit(list_body.x, list_body.y + 3),
            Some(Hit::Channel(1))
        ));

        chat.active.as_mut().unwrap().history.anchor = Some(Anchor {
            sequence: 1,
            line: 0,
        });
        chat.redraw();
        chat.paint(area(wide), wide, &theme, false, false, true, BACKGROUNDS);
        assert_eq!(chat.paint.history.height + 1, thread_body.height);
        assert_eq!(chat.inlays().last().map(|card| card.0), Some(composer));
        assert!(matches!(
            chat.paint
                .hit(chat.paint.history.x, thread_body.y + thread_body.height - 1),
            Some(Hit::Latest)
        ));
        chat.live_tail();
        chat.redraw();

        let narrow = Size { cols: 40, ..wide };
        chat.paint(
            area(narrow),
            narrow,
            &theme,
            false,
            false,
            true,
            BACKGROUNDS,
        );
        let &[(thread, _, None), (composer, body, Some(6))] = chat.inlays() else {
            panic!("expected stacked thread and composer on a narrow terminal");
        };
        assert_eq!(
            chat.paint.history,
            crate::controller::padded_content(thread, crate::appearance::FANCY_PANE_PADDING)
        );
        assert_eq!(thread.y + thread.height, composer.y + 1);
        assert!(matches!(
            chat.paint.hit(body.x, body.y),
            Some(Hit::OpenChannels)
        ));
        assert_eq!(chat.surface().frame.cursor.y, body.y);

        chat.set_channel_chooser(true);
        chat.paint(
            area(narrow),
            narrow,
            &theme,
            false,
            false,
            true,
            BACKGROUNDS,
        );
        assert!(has_action(&chat, |hit| matches!(hit, Hit::Manage)));
        assert!(has_action(&chat, |hit| matches!(hit, Hit::Create)));
        let [(_, body, None)] = chat.inlays() else {
            panic!("expected only the list card");
        };
        assert_eq!(
            chat.surface().frame.rows[usize::from(body.y + 1)].cells[usize::from(body.x + 1)]
                .style
                .background_source,
            theme.selected_style(Role::Accent).background_source
        );

        chat.set_channel_chooser(false);
        chat.catalog.values_mut().next().unwrap().direct = true;
        chat.paint(area(wide), wide, &theme, false, false, true, BACKGROUNDS);
        assert!(!chat.surface().frame.cursor.visible);
        assert!(!has_action(&chat, |hit| matches!(hit, Hit::Composer)));
    }

    #[test]
    fn alt_click_picks_the_full_chat_image_and_does_not_send_a_pane_click() {
        use bkpr_protocol::{Image, ImageLayer, PixelFormat, Placement};
        use std::sync::Arc;

        let (mut app, input) = fixture();
        attach_fixture(&mut app);
        let query = app.colors.graphics.begin();
        let query = std::str::from_utf8(&query).unwrap();
        let id = query.split("i=").nth(1).unwrap().split(',').next().unwrap();
        app.colors.feed(format!("graphics;Gi={id};OK").as_bytes());
        crate::app::tests::show_chat(&mut app, "workspace");
        open_channel(&mut app.chat, 0);
        let size = size();
        let theme = Theme::default();
        let outer = app.chat_content(app.screen_geometry(size).1);
        app.chat
            .paint(outer, size, &theme, false, true, true, BACKGROUNDS);
        let image = Arc::new(Image {
            id: 7,
            generation: 19,
            width: 6,
            height: 5,
            format: PixelFormat::Rgba,
            pixels: [80, 90, 100, 255].repeat(30),
            source: None,
        });
        let graphics = app.chat.paint.images.frame_for(&image);
        graphics.images.push(Arc::clone(&image));
        graphics.placements.push(Placement {
            image_id: image.id,
            generation: image.generation,
            placement_id: 1,
            col: 2,
            row: 1,
            offset_x: 0,
            offset_y: 0,
            width: size.cell_width,
            height: size.cell_height,
            source_x: 1,
            source_y: 2,
            source_width: 3,
            source_height: 2,
            layer: ImageLayer::AboveText,
            z: 0,
        });
        let area = app.chat.history_area();
        let hits = Scene {
            size,
            surfaces: vec![Surface {
                id: "ui:chat",
                rect: outer,
                frame: &app.chat.surface().frame,
                palette: None,
                selection: &[],
                search: &[],
                focused: true,
                faint: false,
                content: SurfaceContent::Cells,
            }],
        }
        .hit_map();
        let preview = (area.x + 2, area.y + 1);
        pointer(&mut app, size, &hits, (area.x + 3, preview.1), 8, 'M');
        pointer(&mut app, size, &hits, (area.x + 3, preview.1), 8, 'm');
        assert!(app.image_viewer.is_none());
        pointer(&mut app, size, &hits, preview, 0, 'M');
        pointer(&mut app, size, &hits, preview, 0, 'm');
        assert!(app.image_viewer.is_none());
        pointer(&mut app, size, &hits, preview, 8, 'M');
        pointer(&mut app, size, &hits, preview, 8, 'm');
        let mut viewer = UiSurface::new(size);
        app.image_viewer
            .as_ref()
            .unwrap()
            .paint(&mut viewer, &theme, |_, _| false);
        assert!(Arc::ptr_eq(&viewer.frame.images[0], &image));
        let placement = &viewer.frame.placements[0];
        assert_eq!((placement.source_width, placement.source_height), (6, 5));
        while let Ok(operation) = input.try_recv() {
            assert!(!matches!(
                operation,
                bkpr_protocol::Operation::Pane {
                    request: bkpr_protocol::PaneRequest::Mouse { .. },
                    ..
                }
            ));
        }
    }

    #[test]
    fn chat_image_shards_split_resources_and_reuse_stable_surface_ids() {
        use bkpr_protocol::{Image, ImageLayer, PixelFormat, Placement};
        use std::sync::Arc;

        let size = Size {
            cols: 20,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        };
        let image = |id| {
            Arc::new(Image {
                id,
                generation: 7,
                width: 1,
                height: 1,
                format: PixelFormat::Rgba,
                pixels: vec![1, 2, 3, 255],
                source: None,
            })
        };
        let first = image(1);
        let second = image(2);
        let third = image(3);
        let mount = |shards: &mut ImageShards, image: &Arc<Image>, col: i32| {
            let frame = shards.frame_for(image);
            frame.images.push(Arc::clone(image));
            frame.placements.push(Placement {
                image_id: image.id,
                generation: image.generation,
                placement_id: 1,
                col,
                row: 0,
                offset_x: 0,
                offset_y: 0,
                width: 8,
                height: 16,
                source_x: 0,
                source_y: 0,
                source_width: 1,
                source_height: 1,
                layer: ImageLayer::AboveText,
                z: 0,
            });
        };
        let mut shards = ImageShards::new(size);
        mount(&mut shards, &first, 0);
        let first_id = shards.surfaces().next().unwrap().0.to_owned();
        mount(&mut shards, &second, 1);
        assert_eq!(shards.shards.len(), 2);
        assert!(shards.surfaces().all(|(_, frame)| frame.images.len() == 1));
        assert!(
            shards
                .surfaces()
                .any(|(_, frame)| frame.placements[0].col == 0)
        );
        assert!(
            shards
                .surfaces()
                .any(|(_, frame)| frame.placements[0].col == 1)
        );

        shards.begin_frame(size);
        assert!(shards.surfaces().next().is_none());
        mount(&mut shards, &first, 0);
        mount(&mut shards, &second, 1);
        assert_eq!(shards.shards.len(), 2);
        assert_eq!(shards.shards[0].id, first_id);
        mount(&mut shards, &third, 2);
        assert_eq!(shards.shards.len(), 3);
        assert!(shards.surfaces().all(|(id, frame)| {
            id.starts_with("ui:chat-images:")
                && frame.images.len() == 1
                && frame.placements.len() == 1
        }));
    }

    #[test]
    fn channel_drag_copies_logical_text_and_retires_at_geometry_change() {
        let (mut app, input) = fixture();
        attach_fixture(&mut app);
        app.pane_padding = crate::appearance::FANCY_PANE_PADDING;
        crate::app::tests::show_chat(&mut app, "workspace");
        open_channel(&mut app.chat, 2);
        let job = app.chat.next_job(false).unwrap().0;
        let job = app.chat.track(job);
        let entries = [
            "**界**  one two three  four five six seven eight\nlast",
            "終 tail",
        ]
        .into_iter()
        .enumerate()
        .map(|(index, text)| {
            Entry::new(
                CopyAction::Save,
                ChannelMessage {
                    attachment_spans: Vec::new(),
                    message: MessageSummary {
                        id: MessageId(format!("message-{index}")),
                        sequence: index as u64 + 1,
                        author: Participant {
                            id: ParticipantId("workspace-user".into()),
                            kind: ParticipantKind::User,
                            display_name: "User".into(),
                        },
                        posted_at_ms: 0,
                        intent: PostIntent::Note,
                        mentions: Vec::new(),
                        mention_spans: Vec::new(),
                        coordinator_addressee: None,
                        event: None,
                        reply_to: None,
                        attachments: Vec::new(),
                        source: None,
                        role: None,
                    },
                    text: text.into(),
                    attachments: Vec::new(),
                    current_delegation: None,
                    author_harness: None,
                    author_model: None,
                    question_form: None,
                    question_answer: None,
                },
            )
        })
        .collect();
        assert!(
            app.chat
                .complete(
                    &job,
                    Ok(Completion::History {
                        cursor: ChannelCursor {
                            channel_id: ChannelId("fixture-channel".into()),
                            sequence: 2,
                        },
                        entries,
                        older: false,
                        supports_attachment_spans: false,
                    }),
                )
                .is_none()
        );
        let size = size();
        let theme = Theme::default();
        let outer = app.chat_content(app.screen_geometry(size).1);
        app.chat
            .paint(outer, size, &theme, false, false, true, BACKGROUNDS);
        let frame = &app.chat.surface().frame;
        let hits = Scene {
            size,
            surfaces: vec![Surface {
                palette: None,
                id: "ui:chat",
                content: SurfaceContent::Cells,
                rect: outer,
                frame,
                selection: &[],
                search: &[],
                focused: true,
                faint: false,
            }],
        }
        .hit_map();
        let locate = |glyph: &str| {
            frame
                .rows
                .iter()
                .enumerate()
                .find_map(|(y, row)| {
                    let x = row.cells.iter().position(|cell| cell.text == glyph)?;
                    Some((x, y))
                })
                .unwrap()
        };
        let (first_x, first_y) = locate("界");
        let (last_x, last_y) = locate("終");
        let to = (outer.x + first_x as u16 + 1, outer.y + first_y as u16);
        let from = (outer.x + last_x as u16 + 1, outer.y + last_y as u16);
        let divider = first_x - 2;
        let ColorSource::Rgb(fill) = BACKGROUNDS[0] else {
            panic!("chat fixture list fill is RGB");
        };
        let expected_divider = crate::appearance::chat_divider_ink(fill);
        let delta = expected_divider
            .into_iter()
            .zip(fill)
            .map(|(a, b)| a.abs_diff(b))
            .max()
            .unwrap();
        assert!((1..=32).contains(&delta));
        assert!(
            frame.rows[app.chat.paint.history.y as usize
                ..usize::from(app.chat.paint.history.y + app.chat.paint.history.height)]
                .iter()
                .all(|row| {
                    let cell = &row.cells[divider];
                    cell.text == "│"
                        && cell.style.foreground_source == ColorSource::Rgb(expected_divider)
                        && cell.style.foreground != cell.style.background
                })
        );
        let blank = &frame.rows[last_y - 1].cells;
        assert!(
            blank[first_x..first_x + 4]
                .iter()
                .all(|cell| cell.text == " ")
        );
        assert!(
            frame.rows[first_y].cells[..first_x]
                .iter()
                .any(|cell| cell.text == "Y" && cell.style.bold)
        );
        let cursor = (frame.cursor.x, frame.cursor.y);
        assert!(frame.cursor.visible);

        pointer(&mut app, size, &hits, from, 0, 'M');
        pointer(&mut app, size, &hits, to, 32, 'M');
        let spans = app.chat.history_selection_spans();
        assert_eq!(spans[0].start, first_x as u16);
        assert_eq!(spans.last().unwrap().end, last_x as u16 + 2);
        assert!(!spans.iter().any(|span| span.row as usize == last_y - 1));
        pointer(&mut app, size, &hits, to, 0, 'm');
        let mut out = Vec::new();
        app.history_clipboard(&mut out).unwrap();
        let expected = b"\x1b]52;c;55WMICBvbmUgdHdvIHRocmVlICBmb3VyIGZpdmUgc2l4IHNldmVuIGVpZ2h0Cmxhc3QK57WC\x1b\\";
        assert_eq!(out, expected);
        out.clear();
        let mut prefix = key("KeyB");
        prefix.modifiers = 2;
        let mut copy = key("KeyY");
        copy.text = "y".into();
        app.key(prefix, &mut out, size, &[]).unwrap();
        app.key(copy, &mut out, size, &[]).unwrap();
        app.history_clipboard(&mut out).unwrap();
        assert_eq!(out, expected);
        out.clear();

        let mut typed = key("KeyX");
        typed.text = "x".into();
        app.key(typed, &mut out, size, &[]).unwrap();
        app.chat
            .paint(outer, size, &theme, false, false, true, BACKGROUNDS);
        let frame = &app.chat.surface().frame;
        assert_eq!(
            frame.rows[cursor.1 as usize].cells[cursor.0 as usize].text,
            "x"
        );
        assert!(frame.cursor.visible);

        pointer(&mut app, size, &hits, from, 0, 'M');
        pointer(&mut app, size, &hits, to, 32, 'M');
        let resized = Size {
            cols: size.cols - 4,
            ..size
        };
        let outer = app.chat_content(app.screen_geometry(resized).1);
        app.chat
            .paint(outer, resized, &theme, false, false, true, BACKGROUNDS);
        pointer(&mut app, resized, &hits, to, 0, 'm');
        app.history_clipboard(&mut out).unwrap();
        assert!(out.is_empty());
        assert!(app.chat.history_selection_spans().is_empty());
        assert!(app.pointer_capture.is_none());
        assert!(input.try_recv().is_err());
    }

    #[test]
    fn a_running_widget_keeps_stop_and_its_state_readable_in_any_slot() {
        let key = inline_widget::Key {
            sequence: 1,
            image: 0,
        };
        for (width, height, graphics, state) in [
            (80, 40, true, None),
            (80, 3, true, Some("Paused: needs more room")),
            (80, 40, false, Some("Paused: needs Kitty graphics")),
        ] {
            let mut message = attachment_post(1, &["card.psychoscript"]).message;
            message.text = format!("![{}](attachment:file-1-0)", "long name ".repeat(12));
            message.attachments[0].file.as_mut().unwrap().mime_type =
                crate::channel_files::WIDGET_MIME.into();
            let mut entries = VecDeque::from([Entry::new(CopyAction::Save, message)]);
            let area = Rect {
                x: 2,
                y: 1,
                width,
                height,
            };
            let screen = Size {
                cols: width + 4,
                rows: 44,
                ..size()
            };
            let mut paint = Paint {
                history: area,
                surface: UiSurface::new(screen),
                images: ImageShards::new(area.size(screen)),
                widget: inline_widget::InlineWidgets::unanswered(key, Some(5)),
                ..Paint::default()
            };
            let _ = paint_history(
                &mut paint,
                &mut entries,
                &[],
                &mut chat_images::Cache::default(),
                &mut Vec::new(),
                &ChannelId("fixture-channel".into()),
                Some(Anchor {
                    sequence: 1,
                    line: 0,
                }),
                &Theme::default(),
                graphics,
                None,
            );
            let has = |wanted: fn(&Hit) -> bool| paint.hits.iter().any(|(_, hit)| wanted(hit));
            assert!(has(|hit| matches!(
                hit,
                Hit::WidgetControl { running: true, .. }
            )));
            assert_eq!(
                has(|hit| matches!(hit, Hit::Widget(_))),
                state.is_none(),
                "{state:?}"
            );
            if let Some(state) = state {
                let rows = &paint.surface.frame.rows;
                assert!(rows.iter().any(|row| {
                    let line: String = row.cells.iter().map(|cell| cell.text.as_str()).collect();
                    line.contains(state)
                }));
            }
        }
    }

    #[test]
    fn quoted_widget_keeps_stop_after_a_full_page_of_run_buttons() {
        let key = inline_widget::Key {
            sequence: 1,
            image: inline_widget::CONTROLS,
        };
        let mut message = attachment_post(1, &["card.psychoscript"]).message;
        message.attachments[0].file.as_mut().unwrap().mime_type =
            crate::channel_files::WIDGET_MIME.into();
        message.attachments[0].byte_len = 128;
        message.text =
            "![card](attachment:file-1-0)\n\n".repeat(key.image) + "> ![last](attachment:file-1-0)";
        let mut entries = VecDeque::from([Entry::new(CopyAction::Save, message)]);
        let screen = Size {
            cols: 84,
            rows: 100,
            ..size()
        };
        let history = Rect {
            x: 2,
            y: 1,
            width: 80,
            height: 96,
        };
        let mut paint = Paint {
            history,
            surface: UiSurface::new(screen),
            images: ImageShards::new(history.size(screen)),
            widget: inline_widget::InlineWidgets::unanswered(key, Some(5)),
            ..Paint::default()
        };
        paint
            .widget
            .set_support(&inline_widget::ready("/nonexistent/host"));
        let _ = paint_history(
            &mut paint,
            &mut entries,
            &[],
            &mut chat_images::Cache::default(),
            &mut Vec::new(),
            &ChannelId("fixture".into()),
            None,
            &Theme::default(),
            true,
            None,
        );
        let controls = paint
            .hits
            .iter()
            .filter(|(_, hit)| matches!(hit, Hit::WidgetControl { .. }))
            .count();
        assert_eq!(controls, inline_widget::CONTROLS);
        let columns = &entries[0].layout.illustrations()[key.image].columns;
        assert!(columns.start > 0);
        let x = history_body(history).0.x + columns.start;
        assert!(paint.hits.iter().any(|(rect, hit)| rect.x == x
            && matches!(hit, Hit::WidgetControl { key: own, running: true, .. } if *own == key)));
        assert!(
            paint
                .hits
                .iter()
                .any(|(rect, hit)| rect.x == x && matches!(hit, Hit::Widget(own) if *own == key))
        );
    }

    #[test]
    fn a_widget_gets_its_rows_back_when_the_history_grows_again() {
        let key = inline_widget::Key {
            sequence: 1,
            image: 0,
        };
        let mut message = attachment_post(1, &["card.psychoscript"]).message;
        message.text = "![card](attachment:file-1-0)\n\nAfter".into();
        message.attachments[0].file.as_mut().unwrap().mime_type =
            crate::channel_files::WIDGET_MIME.into();
        let mut entries = VecDeque::from([Entry::new(CopyAction::Save, message)]);
        let mut paint = Paint {
            widget: inline_widget::InlineWidgets::unanswered(key, Some(5)),
            ..Paint::default()
        };
        // The second height stops something else, so only the last change is a height.
        for (height, rows) in [(20, 6), (3, 1), (20, 6), (12, 6)] {
            let area = Rect {
                x: 0,
                y: 0,
                width: 80,
                height,
            };
            let screen = Size { rows: 44, ..size() };
            paint.history = area;
            paint.surface = UiSurface::new(screen);
            paint.images = ImageShards::new(area.size(screen));
            if height == 3 {
                paint.widget.retire(inline_widget::Key {
                    sequence: 9,
                    image: 0,
                });
            }
            let _ = paint_history(
                &mut paint,
                &mut entries,
                &[],
                &mut chat_images::Cache::default(),
                &mut Vec::new(),
                &ChannelId("fixture-channel".into()),
                None,
                &Theme::default(),
                true,
                None,
            );
            let slots = entries[0].layout.illustrations();
            assert_eq!(slots[0].rows.len(), rows, "{height} rows of history");
        }
    }

    #[test]
    fn a_posted_widget_offers_run_and_starts_nothing_by_itself() {
        let mime = crate::channel_files::WIDGET_MIME;
        for (mime, bytes, graphics, offered, shown) in [
            (
                mime,
                900,
                true,
                true,
                "card · can't use files, the network or Bkpr",
            ),
            (
                mime,
                900,
                false,
                false,
                "Widget: needs Kitty graphics · card",
            ),
            (mime, 65_537, true, false, "Widget: too large"),
            (mime, 901, true, false, "can't run on this computer"),
            (
                mime,
                902,
                true,
                false,
                "Widget off (set BKPR_WIDGETS=1) · card",
            ),
            ("text/javascript", 900, true, false, "[image: card]"),
        ] {
            let mut message = attachment_post(1, &["card.psychoscript"]).message;
            message.text = "Before\n\n![card](attachment:file-1-0)\n\nAfter".into();
            message.attachments[0].byte_len = bytes;
            message.attachments[0].file.as_mut().unwrap().mime_type = mime.into();
            let mut entries = VecDeque::from([Entry::new(CopyAction::Save, message)]);
            let area = Rect {
                x: 2,
                y: 1,
                width: 80,
                height: 40,
            };
            let screen = Size {
                cols: 84,
                rows: 44,
                ..size()
            };
            let host = std::path::PathBuf::from("/nonexistent/host");
            let mut paint = Paint {
                history: area,
                surface: UiSurface::new(screen),
                images: ImageShards::new(area.size(screen)),
                widget: inline_widget::InlineWidgets::with_host(
                    host,
                    crate::transport::Endpoint::unmanaged(std::path::Path::new(
                        "/nonexistent/socket",
                    )),
                ),
                ..Paint::default()
            };
            if bytes == 901 {
                paint.widget.set_support(&inline_widget::Support::Missing);
            }
            if bytes == 902 {
                paint.widget.set_support(&inline_widget::Support::Off);
            }
            let mut wanted = Vec::new();
            let _ = paint_history(
                &mut paint,
                &mut entries,
                &[],
                &mut chat_images::Cache::default(),
                &mut wanted,
                &ChannelId("fixture-channel".into()),
                None,
                &Theme::default(),
                graphics,
                None,
            );
            let run = paint
                .hits
                .iter()
                .any(|(_, hit)| matches!(hit, Hit::WidgetControl { running: false, .. }));
            assert_eq!(run, offered, "{mime} {bytes} {graphics}");
            for slot in entries[0].layout.illustrations() {
                assert_eq!(slot.rows.len(), 1, "no space is reserved before Run");
            }
            assert!(wanted.is_empty(), "nothing is fetched before Run");
            assert!(
                paint.widget.wake_fds().next().is_none(),
                "nothing runs before Run"
            );
            assert_eq!(entries[0].file_grid.len(), 1, "the source stays a file");
            let rows = &paint.surface.frame.rows;
            assert!(
                rows.iter().any(|row| {
                    let line: String = row.cells.iter().map(|cell| cell.text.as_str()).collect();
                    line.contains(shown)
                }),
                "{shown}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_stop_and_teardown_use_the_exact_painted_widget_and_channel() {
        use std::{
            io::Read,
            os::unix::{fs::PermissionsExt, net::UnixListener},
            time::Duration,
        };

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("channels.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let host = directory.path().join("host");
        // A trusted executable for admission. No fetch reply is ever sent,
        // so the worker must cancel before it can attempt to execute it.
        std::fs::write(&host, b"").unwrap();
        std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o500)).unwrap();
        let endpoint = crate::transport::Endpoint::registered_fixture(&socket, "fixture-session");
        let mut chat = Chat::new(&endpoint);
        open_channel(&mut chat, 1);
        let here = chat.active.as_ref().unwrap().id.clone();
        let there = ChannelId("other-channel".into());
        let mut other = chat.summary().unwrap().clone();
        other.id = there.clone();
        other.name = "#other".into();
        chat.catalog.insert(there.clone(), other);
        let mut post = attachment_post(1, &["first.psychoscript", "second.psychoscript"]).message;
        post.text = "![first](attachment:file-1-0)\n\n![second](attachment:file-1-1)".into();
        for descriptor in &mut post.attachments {
            descriptor.file.as_mut().unwrap().mime_type = crate::channel_files::WIDGET_MIME.into();
        }
        let history = &mut chat.active.as_mut().unwrap().history;
        history.entries = VecDeque::from([Entry::new(CopyAction::Save, post)]);
        history.loaded = true;
        chat.offer_widgets(&inline_widget::ready(host));

        let key = |image| inline_widget::Key { sequence: 1, image };
        let draw = |chat: &mut Chat| {
            let theme = Theme::default();
            let screen = Size {
                cols: 84,
                rows: 44,
                ..size()
            };
            let outer = Rect {
                width: screen.cols,
                height: screen.rows,
                ..Rect::default()
            };
            chat.paint(outer, screen, &theme, false, true, true, BACKGROUNDS);
            paint_plain_buttons(chat, &theme);
        };
        let button = |chat: &Chat, image, running| {
            chat.paint
                .hits
                .iter()
                .find_map(|&(rect, hit)| match hit {
                    Hit::WidgetControl {
                        key: target,
                        running: own,
                        ..
                    } if target == key(image) && own == running => Some((rect.x, rect.y)),
                    _ => None,
                })
                .expect("visible Run or Stop button")
        };
        let click = |chat: &mut Chat, from, to| {
            chat.update_button_pointer(Some(from));
            assert!(chat.press_button());
            chat.update_button_pointer(Some(to));
            assert!(matches!(chat.release_button(false), Effect::None));
        };
        let accept = |image| {
            assert!(bkpr_unix::readable(&listener, Duration::from_secs(5)).unwrap());
            let (mut peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let operation = crate::transport::test_wire::read_request(&mut peer)
                .unwrap()
                .operation;
            let bkpr_protocol::Operation::Client { request, .. } = operation else {
                panic!("expected a registered file request");
            };
            assert!(matches!(
                *request,
                bkpr_protocol::Operation::Channels {
                    request: ChannelRequest::ResolveAttachment { channel_id, attachment_id }
                } if channel_id == here && attachment_id.0 == format!("file-1-{image}")
            ));
            peer
        };
        let canceled = |mut peer: std::os::unix::net::UnixStream| {
            assert_eq!(peer.read(&mut [0]).unwrap(), 0, "old fetch is still open");
        };

        draw(&mut chat);
        let first = button(&chat, 0, false);
        let second = button(&chat, 1, false);
        click(&mut chat, first, second);
        assert_eq!(
            chat.widgets().running_count(),
            0,
            "release on another card starts nothing"
        );

        click(&mut chat, second, second);
        let fetch = accept(1);
        assert!(chat.widgets().running(key(1)));
        assert!(!chat.widgets().running(key(0)));
        draw(&mut chat);
        let stop = button(&chat, 1, true);
        click(&mut chat, stop, stop);
        canceled(fetch);
        assert_eq!(chat.widgets().running_count(), 0);

        draw(&mut chat);
        let second = button(&chat, 1, false);
        click(&mut chat, second, second);
        let fetch = accept(1);
        chat.select(there);
        canceled(fetch);
        assert_eq!(chat.widgets().running_count(), 0);

        chat.select(here.clone());
        draw(&mut chat);
        let first = button(&chat, 0, false);
        click(&mut chat, first, first);
        let fetch = accept(0);
        chat.close();
        canceled(fetch);
        assert_eq!(chat.widgets().running_count(), 0);
    }

    #[test]
    fn wheel_over_an_unsubmitted_widget_scrolls_chat_not_hidden_panes() {
        use bkpr_tui_framework::pixel_view::{Fit, TileDamage, View};

        let (mut app, input) = fixture();
        attach_fixture(&mut app);
        crate::app::tests::show_chat(&mut app, "workspace");
        open_channel(&mut app.chat, 1);
        let mut post = attachment_post(1, &[]).message;
        post.text = "Previous paragraph\n\n".repeat(40);
        let history = &mut app.chat.active.as_mut().unwrap().history;
        history.loaded = true;
        history.entries = VecDeque::from([Entry::new(CopyAction::Save, post)]);

        let size = size();
        let theme = Theme::default();
        let outer = app.chat_rect(size).unwrap();
        app.chat
            .paint(outer, size, &theme, false, false, true, BACKGROUNDS);
        let (x, y) = app
            .chat
            .paint
            .hits
            .iter()
            .find_map(|&(rect, hit)| {
                matches!(hit, Hit::History(_)).then_some((outer.x + rect.x, outer.y + rect.y))
            })
            .expect("visible history row");
        let body = Rect {
            x,
            y,
            width: 1,
            height: 1,
        };
        let fit = Fit::new((size.cell_width, size.cell_height), body.size(size)).unwrap();
        let mut view = View::new(fit);
        let mut damage = TileDamage::new(fit);
        damage.set_fixed(true);
        damage.damage(0..size.cell_width, 0..size.cell_height);
        let pixels = vec![255; (size.cell_width * size.cell_height * 4) as usize];
        let update = damage
            .rasterize(&pixels, bkpr_protocol::PixelFormat::Rgba, 1)
            .unwrap()
            .unwrap();
        view.apply(update, &mut Vec::new());
        let host = bkpr_tui_framework::ColorProbe::default();
        let tail = app.chat.paint.start;
        assert!(tail >= 3);
        for (id, offset) in [("other:live", 0), (inline_widget::SURFACES[0], 3)] {
            let hits = Scene {
                size,
                surfaces: vec![
                    Surface {
                        id: "ui:chat",
                        rect: outer,
                        frame: &app.chat.surface().frame,
                        content: SurfaceContent::Cells,
                        palette: None,
                        selection: &[],
                        search: &[],
                        focused: true,
                        faint: false,
                    },
                    view.surface(id, body, size, &host).unwrap(),
                ],
            }
            .hit_map();
            assert_eq!(
                hits.hit_test(x, y),
                None,
                "unsubmitted pixels cannot take a click"
            );
            pointer(&mut app, size, &hits, (x, y), 64, 'M');
            assert_eq!(app.chat.paint.start, tail - offset);
        }
        assert!(input.try_recv().is_err());
    }

    #[test]
    fn inline_images_keep_attachment_authority_actions_and_following_prose() {
        let mut message = attachment_post(1, &["diagram.png", "report.pdf"]).message;
        message.attachments[0].file.as_mut().unwrap().mime_type = "image/png".into();
        message.text = "Before\n\n![diagram 界](attachment:file-1-0)\n\n![same image](attachment:file-1-0)\n\nAfter with [Image 1] and [File 2]".into();
        annotate_attachment(&mut message, 0, "[Image 1]");
        annotate_attachment(&mut message, 1, "[File 2]");
        for graphics in [false, true] {
            for width in [24, 64] {
                let mut entries = VecDeque::from([Entry::new(CopyAction::Save, message.clone())]);
                let area = Rect {
                    x: 2,
                    y: 1,
                    width,
                    height: 50,
                };
                let screen = Size {
                    cols: width + 4,
                    rows: 54,
                    ..size()
                };
                let target = CardKey {
                    sequence: 1,
                    slot: 0,
                };
                let mut paint = Paint {
                    history: area,
                    surface: UiSurface::new(screen),
                    images: ImageShards::new(area.size(screen)),
                    ..Paint::default()
                };
                paint.cards.focus = Some((target, 0));
                let mut wanted = Vec::new();
                let mut images = chat_images::Cache::default();
                let channel = ChannelId("fixture-channel".into());
                let image = &message.attachments[0].id;
                let kind = chat_images::ImageClass::Inline;
                images.start_frame();
                let flight = images.begin(&channel, image, kind).unwrap();
                images
                    .finish(
                        &channel,
                        image,
                        kind,
                        flight,
                        Ok(Some(chat_images::ready_png())),
                    )
                    .unwrap();
                let _ = paint_history(
                    &mut paint,
                    &mut entries,
                    &[],
                    &mut images,
                    &mut wanted,
                    &channel,
                    None,
                    &Theme::default(),
                    graphics,
                    None,
                );
                assert_eq!(
                    paint
                        .images
                        .surfaces()
                        .map(|(_, frame)| frame.placements.len())
                        .sum::<usize>(),
                    2 * usize::from(graphics)
                );
                assert_eq!(paint.images.surfaces().count(), usize::from(graphics));
                let entry = &entries[0];
                assert_eq!(entry.file_grid.len(), 2);
                assert_eq!(entry.layout.illustrations().len(), 2);
                assert_eq!(
                    wanted,
                    if graphics {
                        let attachment = &entry.message.attachments[0];
                        vec![
                            chat_images::ImageWant {
                                attachment: attachment.id.clone(),
                                request: chat_images::ImageRequest::InlineFile {
                                    byte_len: attachment.byte_len,
                                },
                            },
                            chat_images::ImageWant {
                                attachment: attachment.id.clone(),
                                request: chat_images::ImageRequest::Thumbnail,
                            },
                        ]
                    } else {
                        vec![]
                    }
                );
                let lines: Vec<String> = paint
                    .surface
                    .frame
                    .rows
                    .iter()
                    .map(|row| row.cells.iter().map(|cell| cell.text.as_str()).collect())
                    .collect();
                let before = lines
                    .iter()
                    .position(|line| line.contains("Before"))
                    .unwrap();
                let after = lines
                    .iter()
                    .position(|line| line.contains("After"))
                    .unwrap();
                let references: Vec<_> = paint
                    .hits
                    .iter()
                    .filter_map(|&(rect, hit)| match hit {
                        Hit::FileReference(key) => Some((rect, key.slot)),
                        _ => None,
                    })
                    .collect();
                for (rect, slot) in &references {
                    assert!(usize::from(rect.y) >= after);
                    assert_eq!(
                        paint.hit(rect.x, rect.y),
                        Some(Hit::FileReference(CardKey {
                            sequence: 1,
                            slot: *slot,
                        }))
                    );
                }
                assert_eq!(references.len(), 2);
                assert!(paint.button_at((area.x, after as u16)).is_none());
                assert!(
                    after
                        > before
                            + markdown::Illustration::new(
                                width,
                                screen.cell_width,
                                screen.cell_height,
                                graphics
                            )
                            .height()
                );
                let button = paint
                    .hits
                    .iter()
                    .find_map(|&(rect, hit)| (hit == Hit::FileAction(target, 0)).then_some(rect))
                    .unwrap();
                assert!(usize::from(button.y) > after);
                assert_eq!(
                    paint.hit(button.x, button.y),
                    Some(Hit::FileAction(target, 0))
                );
                assert_eq!(
                    paint
                        .hits
                        .iter()
                        .filter(|(_, hit)| *hit == Hit::File(target))
                        .count(),
                    1
                );
            }
        }
        let mut unowned = attachment_post(2, &[]).message;
        unowned.text = "![not in this post](attachment:file-1-0)".into();
        let mut entry = Entry::new(CopyAction::Save, unowned);
        entry.wrap((40, true, (8, 16)), (0, true), |_| None, |_| 0);
        assert!(entry.layout.illustrations().is_empty());
        assert_eq!(entry.inline_files, [None]);
        assert!(entry.file_grid.is_empty());
    }

    #[test]
    fn clipped_and_offscreen_inline_images_leave_the_card_thumbnail_pickable() {
        let mut message = attachment_post(1, &["diagram.png"]).message;
        message.attachments[0].file.as_mut().unwrap().mime_type = "image/png".into();
        message.text = "![diagram](attachment:file-1-0)\n\nText before the card.".into();
        let channel = ChannelId("fixture-channel".into());
        let id = &message.attachments[0].id;
        let mut images = chat_images::Cache::default();
        images.start_frame();
        for kind in [
            chat_images::ImageClass::Inline,
            chat_images::ImageClass::Thumbnail,
        ] {
            let flight = images.begin(&channel, id, kind).unwrap();
            images
                .finish(
                    &channel,
                    id,
                    kind,
                    flight,
                    Ok(Some(chat_images::ready_png())),
                )
                .unwrap();
        }
        let original = images.inline_visible(&channel, id).unwrap().key();
        let thumbnail = images.thumbnail_visible(&channel, id).unwrap().key();
        assert_ne!(original, thumbnail);

        for (rows, inline_visible) in [(4, false), (8, true)] {
            let mut entries = VecDeque::from([Entry::new(CopyAction::Save, message.clone())]);
            let screen = Size {
                cols: 60,
                rows,
                ..size()
            };
            let area = Rect {
                width: screen.cols,
                height: screen.rows,
                ..Rect::default()
            };
            let mut chat = Chat {
                paint: Paint {
                    history: area,
                    surface: UiSurface::new(screen),
                    images: ImageShards::new(area.size(screen)),
                    ..Paint::default()
                },
                ..Chat::default()
            };
            let mut wanted = Vec::new();
            let _ = paint_history(
                &mut chat.paint,
                &mut entries,
                &[],
                &mut images,
                &mut wanted,
                &channel,
                None,
                &Theme::default(),
                true,
                None,
            );
            let placement = |key| {
                chat.image_surfaces().find_map(|(_, _, frame)| {
                    (frame.images[0].key() == key).then(|| frame.placements[0].clone())
                })
            };
            let preview = placement(thumbnail).expect("visible card has its own image");
            let card_point = (preview.col as u16 + 1, preview.row as u16 + 1);
            assert_eq!(chat.image_at(card_point).unwrap().key(), thumbnail);
            assert_eq!(
                chat.paint.hit(card_point.0, card_point.1),
                Some(Hit::File(CardKey {
                    sequence: 1,
                    slot: 0
                }))
            );
            let mut expected = Vec::new();
            if inline_visible {
                let image = placement(original).expect("inline image extends into the viewport");
                assert!(image.row < 0);
                assert_eq!(
                    chat.image_at((image.col as u16 + 1, 0)).unwrap().key(),
                    original
                );
                expected.push(chat_images::ImageWant {
                    attachment: id.clone(),
                    request: chat_images::ImageRequest::inline(&message.attachments[0]),
                });
            } else {
                assert!(placement(original).is_none());
            }
            expected.push(chat_images::ImageWant {
                attachment: id.clone(),
                request: chat_images::ImageRequest::Thumbnail,
            });
            assert_eq!(wanted, expected);
        }
    }

    fn annotate_attachment(message: &mut ChannelMessage, slot: usize, caption: &str) {
        let start = message.text.find(caption).expect("fixture caption") as u32;
        message
            .attachment_spans
            .push(bkpr_protocol::channels::ChannelAttachmentSpan {
                start,
                end: start + caption.len() as u32,
                attachment_id: message.attachments[slot].id.clone(),
            });
    }

    #[test]
    fn draft_and_posted_pills_use_catalog_glyphs_without_moving_plain_captions_or_hits() {
        let files = [
            ("report.pdf", "application/pdf"),
            ("tmux.conf", "text/plain"),
        ];
        let mut message = attachment_post(1, &files.map(|(name, _)| name)).message;
        message.attachments[1].file.as_mut().unwrap().mime_type = "text/plain".into();
        message.text = "Before [File 1] [File 2] after".into();
        let captions = ["[File 1]", "[File 2]"];
        for (slot, caption) in captions.into_iter().enumerate() {
            annotate_attachment(&mut message, slot, caption);
        }
        let mut chat = thread_with_posts(VecDeque::from([Entry::new(CopyAction::Save, message)]));
        draft_file_rows(&mut chat, files);

        let mut renderer = AttachmentPaint::new(size());
        renderer.paint(&mut chat);
        let hit = |slot| Hit::FileReference(CardKey { sequence: 1, slot });
        let posted = [0, 1].map(|slot| hit_rect(&chat, hit(slot)).unwrap());
        let draft = [0, 1].map(|slot| chat.paint.draft_references[slot].key.rect);
        for slot in 0..2 {
            assert_eq!(
                rect_text(&chat.surface().frame, posted[slot]),
                captions[slot]
            );
            assert_eq!(
                rect_text(&chat.surface().frame, draft[slot]),
                captions[slot]
            );
        }

        renderer.load_materials();
        renderer.paint(&mut chat);
        let keys = ["pdf", "tmux.conf"];
        for slot in 0..2 {
            let glyph = devicons::icon_for_file(std::path::Path::new(keys[slot]), &None).icon;
            let expected = format!("{glyph} File {}", slot + 1);
            assert_eq!(hit_rect(&chat, hit(slot)), Some(posted[slot]));
            assert_eq!(chat.paint.draft_references[slot].key.rect, draft[slot]);
            assert_eq!(rect_text(&chat.surface().frame, posted[slot]), expected);
            assert_eq!(rect_text(&chat.surface().frame, draft[slot]), expected);
        }
    }

    #[test]
    fn typing_after_a_stationary_draft_caption_restores_cells_without_replacing_effects() {
        let mut message = attachment_post(1, &["posted.pdf"]).message;
        message.text = "Open [File 1]".into();
        annotate_attachment(&mut message, 0, "[File 1]");
        let mut chat = thread_with_posts(VecDeque::from([Entry::new(CopyAction::Save, message)]));
        draft_file_rows(&mut chat, [("diagram.png", "image/png")]);
        let mut renderer = AttachmentPaint::new(size());
        renderer.load_materials();
        renderer.paint(&mut chat);

        let hit = Hit::FileReference(CardKey {
            sequence: 1,
            slot: 0,
        });
        let posted = hit_rect(&chat, hit).unwrap();
        let draft = chat.paint.draft_references[0].key.rect;
        let draft_text = rect_text(&chat.surface().frame, draft);
        let posted_text = rect_text(&chat.surface().frame, posted);
        assert_ne!(draft_text, "[Image 1]");
        let caret = chat.surface().frame.cursor.x;
        let effects = renderer.effects.clone();
        let controls = chat.paint.controls_key;
        assert!(controls.is_some());

        chat.key(&type_x(), false);
        renderer.paint_cells(&mut chat);
        let frame = &chat.surface().frame;
        assert_eq!(rect_text(frame, row(caret, draft.y, 1)), "x");
        assert_eq!(rect_text(frame, draft), draft_text);
        assert_eq!(rect_text(frame, posted), posted_text);
        assert!(chat.paint.controls_key == controls);
        renderer.paint(&mut chat);
        assert_eq!(renderer.effects, effects);

        chat.key(&key("ArrowLeft"), false);
        chat.key(&key("ArrowLeft"), false);
        chat.key(&type_x(), false);
        renderer.paint(&mut chat);
        let moved = row(draft.x + 1, draft.y, draft.width);
        assert_eq!(rect_text(&chat.surface().frame, moved), draft_text);
        assert_ne!(renderer.effects.placements, effects.placements);
        assert_eq!(hit_rect(&chat, hit), Some(posted));
    }

    #[test]
    fn attachment_reference_opens_only_the_matching_post_slot() {
        let posts = [1, 2].map(|sequence| {
            let mut message = attachment_post(sequence, &["first.pdf", "second.pdf"]).message;
            message.text = "Plain [File 2], actual [File 2].".into();
            let start = message.text.rfind("[File 2]").unwrap() as u32;
            message.attachment_spans.push(ChannelAttachmentSpan {
                start,
                end: start + 8,
                attachment_id: message.attachments[1].id.clone(),
            });
            Entry::new(CopyAction::Save, message)
        });
        let mut chat = thread_with_posts(VecDeque::from(posts));
        let mut renderer = AttachmentPaint::new(size());
        renderer.paint(&mut chat);
        let reference = |chat: &Chat, sequence| {
            let (rect, _) = chat
                .paint
                .hits
                .iter()
                .find(|(_, hit)| *hit == Hit::FileReference(CardKey { sequence, slot: 1 }))
                .unwrap();
            (rect.x, rect.y)
        };
        let wanted = reference(&chat, 1);
        let other = reference(&chat, 2);
        let literal = (wanted.0 - text_width("[File 2], actual ") as u16, wanted.1);
        chat.update_button_pointer(Some(literal));
        assert!(!chat.press_button());
        assert!(matches!(
            chat.release_button(false),
            super::super::Effect::None
        ));
        chat.update_button_pointer(Some(wanted));
        assert!(chat.press_button());
        chat.update_button_pointer(Some(other));
        assert!(matches!(
            chat.release_button(false),
            super::super::Effect::None
        ));

        chat.update_button_pointer(Some(wanted));
        assert!(chat.press_button());
        let super::super::Effect::Submit(
            super::super::JobKind::File { .. },
            super::super::Job::File(_, attachment, _, _),
        ) = chat.release_button(false)
        else {
            panic!("reference didn't dispatch the posted file action");
        };
        assert_eq!(attachment.id.as_ref(), "file-1-1");
    }

    #[test]
    fn keyboard_activates_a_reference_when_its_card_is_offscreen() {
        let mut message = attachment_post(1, &["first.pdf", "second.pdf"]).message;
        message.text = format!(
            "Before [File 1] and [File 2].\n\n{}",
            "Long body before the card.\n\n".repeat(90)
        );
        annotate_attachment(&mut message, 0, "[File 1]");
        annotate_attachment(&mut message, 1, "[File 2]");
        let mut chat = thread_with_posts(VecDeque::from([Entry::new(CopyAction::Save, message)]));
        chat.active.as_mut().unwrap().history.anchor = Some(Anchor {
            sequence: 1,
            line: 0,
        });
        let mut renderer = AttachmentPaint::new(size());
        renderer.paint(&mut chat);
        assert!(chat.paint.cards.visible.is_empty());
        chat.focus_file(true);
        assert_eq!(chat.focused_file_action(), Some("Open"));
        chat.focus_file(true);
        renderer.paint(&mut chat);
        let super::super::Effect::Submit(
            super::super::JobKind::File { .. },
            super::super::Job::File(_, attachment, _, _),
        ) = chat.activate_focused_file()
        else {
            panic!("reference didn't dispatch the focused posted file action");
        };
        assert_eq!(attachment.id.as_ref(), "file-1-1");
    }

    #[test]
    fn static_repaint_reuses_entry_geometry_without_dimension_lookup() {
        let mut message = attachment_post(1, &["diagram.png"]).message;
        message.attachments[0].file.as_mut().unwrap().mime_type = "image/png".into();
        message.text = "![diagram](attachment:file-1-0)".into();
        let mut entry = Entry::new(CopyAction::Save, message);
        let mut lookups = 0usize;
        entry.wrap(
            (40, true, (8, 16)),
            (3, true),
            |_| {
                lookups += 1;
                None
            },
            |_| 0,
        );
        assert_eq!(lookups, 1);
        entry.wrap(
            (40, true, (8, 16)),
            (3, true),
            |_| {
                lookups += 1;
                None
            },
            |_| 0,
        );
        assert_eq!(lookups, 1);
        entry.wrap(
            (32, true, (8, 16)),
            (3, true),
            |_| {
                lookups += 1;
                None
            },
            |_| 0,
        );
        assert_eq!(lookups, 1);
        entry.wrap(
            (32, true, (8, 16)),
            (4, true),
            |_| {
                lookups += 1;
                None
            },
            |_| 0,
        );
        assert_eq!(lookups, 2);
    }

    #[test]
    fn resolved_inline_dimensions_are_probed_once_per_slot_and_revision() {
        let mut message = attachment_post(1, &["diagram.png"]).message;
        message.attachments[0].file.as_mut().unwrap().mime_type = "image/png".into();
        message.text = "![one](attachment:file-1-0)\n\n![two](attachment:file-1-0)".into();
        let mut entry = Entry::new(CopyAction::Save, message.clone());
        let mut lookups = 0;
        entry.wrap(
            (40, true, (8, 16)),
            (1, true),
            |_| {
                lookups += 1;
                Some((100, 200))
            },
            |_| 0,
        );
        assert_eq!(lookups, 1);
        assert!(entry.geometry.iter().all(|geometry| matches!(
            geometry,
            Some(markdown::IllustrationImage::Sized {
                width: 100,
                height: 200
            })
        )));
        entry.wrap(
            (40, true, (8, 16)),
            (2, true),
            |_| {
                lookups += 1;
                None
            },
            |_| 0,
        );
        assert_eq!(lookups, 1);
        entry.wrap(
            (40, false, (8, 16)),
            (3, true),
            |_| {
                lookups += 1;
                None
            },
            |_| 0,
        );
        entry.wrap(
            (40, true, (8, 16)),
            (4, true),
            |_| {
                lookups += 1;
                None
            },
            |_| 0,
        );
        assert_eq!(lookups, 1);

        let mut unresolved = Entry::new(CopyAction::Save, message);
        let mut lookups = 0;
        unresolved.wrap(
            (40, true, (8, 16)),
            (1, true),
            |_| {
                lookups += 1;
                None
            },
            |_| 0,
        );
        assert_eq!(lookups, 1);
        assert!(
            unresolved
                .geometry
                .iter()
                .all(|geometry| matches!(geometry, Some(markdown::IllustrationImage::Pending)))
        );
        unresolved.wrap(
            (40, true, (8, 16)),
            (2, true),
            |_| {
                lookups += 1;
                Some((80, 40))
            },
            |_| 0,
        );
        assert_eq!(lookups, 2);
        assert!(unresolved.geometry.iter().all(|geometry| matches!(
            geometry,
            Some(markdown::IllustrationImage::Sized {
                width: 80,
                height: 40
            })
        )));
    }

    #[test]
    fn layout_anchor_mapping_preserves_image_and_prose_identity() {
        let document =
            markdown::Document::parse("![a](attachment:a)\n\n![b](attachment:b)\n\nAfter");
        let mut pending = markdown::Layout::default();
        document.layout_illustrations(60, (10, 20), true, &mut pending, |_| {
            Some(markdown::IllustrationImage::Pending)
        });
        let mut packed = markdown::Layout::default();
        document.layout_illustrations(60, (10, 20), true, &mut packed, |_| {
            Some(markdown::IllustrationImage::Sized {
                width: 100,
                height: 100,
            })
        });
        let old_second = pending.illustrations()[1].rows.start;
        let target = layout_anchor_target(&pending, old_second);
        let new_second = packed.illustrations()[1].rows.start;
        assert_eq!(
            resolve_layout_anchor(&packed, target, old_second),
            new_second
        );
        let old_prose = pending.len() - 1;
        let target = layout_anchor_target(&pending, old_prose);
        assert_eq!(
            resolve_layout_anchor(&packed, target, old_prose),
            packed.len() - 1
        );
    }

    #[test]
    fn image_reflow_remaps_a_held_anchor_to_the_same_inline_image() {
        let channel = ChannelId("fixture-channel".into());
        let mut message = attachment_post(1, &["a.png", "b.png"]).message;
        for file in &mut message.attachments {
            file.file.as_mut().unwrap().mime_type = "image/png".into();
        }
        message.text = "![a](attachment:file-1-0)\n\n![b](attachment:file-1-1)\n\nAfter".into();
        for index in 0..20 {
            message.text.push_str(&format!("\n\ntail {index}"));
        }
        let screen = Size {
            cols: 30,
            rows: 24,
            cell_width: 10,
            cell_height: 20,
        };
        let area = Rect {
            x: 0,
            y: 1,
            width: 30,
            height: 20,
        };
        let mut entries = VecDeque::from([Entry::new(CopyAction::Save, message)]);
        let mut cache = chat_images::Cache::default();
        cache.start_frame();
        let mut pending = Paint {
            history: area,
            surface: UiSurface::new(screen),
            images: ImageShards::new(area.size(screen)),
            ..Paint::default()
        };
        let _ = paint_history(
            &mut pending,
            &mut entries,
            &[],
            &mut cache,
            &mut Vec::new(),
            &channel,
            None,
            &Theme::default(),
            true,
            None,
        );
        let prefix = 1 + entries[0].meta_rows();
        let blocks = entries[0].layout.illustrations();
        assert_eq!(blocks.len(), 2);
        assert!(blocks[1].rows.start >= blocks[0].rows.end);
        let held = Some(Anchor {
            sequence: 1,
            line: prefix + blocks[1].rows.start,
        });

        cache.start_frame();
        for id in ["file-1-0", "file-1-1"] {
            let id = AttachmentId(id.into());
            let flight = cache
                .begin(&channel, &id, chat_images::ImageClass::Inline)
                .unwrap();
            assert!(
                cache
                    .finish(
                        &channel,
                        &id,
                        chat_images::ImageClass::Inline,
                        flight,
                        Ok(Some(chat_images::test_loaded(100, 200))),
                    )
                    .is_some()
            );
        }
        let mut packed = Paint {
            history: area,
            surface: UiSurface::new(screen),
            images: ImageShards::new(area.size(screen)),
            ..Paint::default()
        };
        let mapped = paint_history(
            &mut packed,
            &mut entries,
            &[],
            &mut cache,
            &mut Vec::new(),
            &channel,
            held,
            &Theme::default(),
            true,
            None,
        );
        let blocks = entries[0].layout.illustrations();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].rows, blocks[1].rows);
        assert_eq!(
            mapped.map(|anchor| (anchor.sequence, anchor.line)),
            Some((1, prefix + blocks[1].rows.start))
        );
        assert_eq!(packed.start, prefix + blocks[1].rows.start);
    }

    #[test]
    fn image_reflow_invalidates_history_selection_on_changed_text_rows() {
        let mut message = attachment_post(2, &["a.png", "b.png"]).message;
        for file in &mut message.attachments {
            file.file.as_mut().unwrap().mime_type = "image/png".into();
        }
        message.text =
            "![a](attachment:file-2-0)\n\n![b](attachment:file-2-1)\n\nSelectable prose".into();
        let mut chat = thread_with_posts(VecDeque::from([Entry::new(CopyAction::Save, message)]));
        let size = Size {
            cols: 30,
            rows: 40,
            cell_width: 10,
            cell_height: 20,
        };
        let outer = Rect {
            width: size.cols,
            height: size.rows,
            ..Rect::default()
        };
        let theme = Theme::default();
        chat.paint(outer, size, &theme, false, true, true, BACKGROUNDS);
        let row = {
            let entries = &chat.active.as_ref().unwrap().history.entries;
            *chat
                .paint
                .rows
                .iter()
                .find(|row| {
                    row.text(entries)
                        .is_some_and(|view| view.runs().any(|run| run.text.contains("Selectable")))
                })
                .expect("visible prose row")
        };
        assert!(chat.begin_history_selection(
            outer,
            size,
            outer.x + row.x + row.prefix,
            outer.y + row.y,
        ));
        assert!(chat.drag_history_selection(
            outer,
            size,
            outer.x + row.end - 1,
            outer.y + row.y,
            true,
        ));
        assert!(!chat.history_selection_spans().is_empty());

        let channel = ChannelId("fixture-channel".into());
        chat.images.start_frame();
        for id in ["file-2-0", "file-2-1"] {
            let id = AttachmentId(id.into());
            let flight = chat
                .images
                .begin(&channel, &id, chat_images::ImageClass::Inline)
                .unwrap();
            assert!(
                chat.images
                    .finish(
                        &channel,
                        &id,
                        chat_images::ImageClass::Inline,
                        flight,
                        Ok(Some(chat_images::test_loaded(100, 200))),
                    )
                    .is_some()
            );
        }
        chat.redraw();
        chat.paint(outer, size, &theme, false, true, true, BACKGROUNDS);
        assert!(chat.history_selection_spans().is_empty());
        assert!(chat.paint.selection.is_none());
    }

    #[test]
    fn inline_originals_flow_in_cached_rows_and_only_visible_slots_request_jobs() {
        let channel = ChannelId("fixture-channel".into());
        let mut message = attachment_post(1, &["a.png", "b.png"]).message;
        for file in &mut message.attachments {
            file.file.as_mut().unwrap().mime_type = "image/png".into();
        }
        message.text = "![a](attachment:file-1-0)\n\n![b](attachment:file-1-1)".into();
        let mut cache = chat_images::Cache::default();
        cache.start_frame();
        for id in ["file-1-0", "file-1-1"] {
            let id = AttachmentId(id.into());
            let flight = cache
                .begin(&channel, &id, chat_images::ImageClass::Inline)
                .unwrap();
            assert!(
                cache
                    .finish(
                        &channel,
                        &id,
                        chat_images::ImageClass::Inline,
                        flight,
                        Ok(Some(chat_images::test_loaded(100, 200))),
                    )
                    .is_some()
            );
        }
        cache.start_frame();
        let screen = Size {
            cols: 30,
            rows: 24,
            cell_width: 10,
            cell_height: 20,
        };
        let area = Rect {
            x: 0,
            y: 1,
            width: 30,
            height: 20,
        };
        let mut entries = VecDeque::from([Entry::new(CopyAction::Save, message)]);
        let mut paint = Paint {
            history: area,
            surface: UiSurface::new(screen),
            images: ImageShards::new(area.size(screen)),
            ..Paint::default()
        };
        let mut wanted = Vec::new();
        let _ = paint_history(
            &mut paint,
            &mut entries,
            &[],
            &mut cache,
            &mut wanted,
            &channel,
            None,
            &Theme::default(),
            true,
            None,
        );
        let entry = &entries[0];
        let blocks = entry.layout.illustrations();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].rows, 0..8);
        assert_eq!(blocks[1].rows, 0..8);
        assert_eq!(blocks[0].columns, 0..8);
        assert_eq!(blocks[1].columns, 9..17);
        let inline: Vec<_> = wanted
            .iter()
            .filter(|want| want.request.class() == chat_images::ImageClass::Inline)
            .collect();
        assert_eq!(inline.len(), 2);
        assert_eq!(inline[0].attachment, AttachmentId("file-1-0".into()));
        assert_eq!(inline[1].attachment, AttachmentId("file-1-1".into()));
        let frames: Vec<_> = paint.images.surfaces().map(|(_, frame)| frame).collect();
        assert_eq!(frames.len(), 2);
        assert!(frames.iter().all(|frame| frame.placements.len() == 1));
        assert_eq!(frames[0].placements[0].col, 0);
        assert_eq!(frames[1].placements[0].col, 9);
        assert_eq!(frames[0].placements[0].width, 80);
        assert_eq!(frames[0].placements[0].height, 160);

        let mut scroll_message = attachment_post(1, &["a.png", "b.png"]).message;
        for file in &mut scroll_message.attachments {
            file.file.as_mut().unwrap().mime_type = "image/png".into();
        }
        scroll_message.text = "![a](attachment:file-1-0)\n\n![b](attachment:file-1-1)\n\n".into();
        for index in 0..30 {
            scroll_message.text.push_str(&format!("tail {index}\n\n"));
        }
        let mut entries = VecDeque::from([Entry::new(CopyAction::Save, scroll_message)]);
        let short_area = Rect { height: 10, ..area };
        let mut paint = Paint {
            history: short_area,
            surface: UiSurface::new(screen),
            images: ImageShards::new(short_area.size(screen)),
            ..Paint::default()
        };
        let mut wanted = Vec::new();
        cache.start_frame();
        let _ = paint_history(
            &mut paint,
            &mut entries,
            &[],
            &mut cache,
            &mut wanted,
            &channel,
            None,
            &Theme::default(),
            true,
            None,
        );
        assert!(
            !wanted
                .iter()
                .any(|want| want.request.class() == chat_images::ImageClass::Inline)
        );
        assert!(paint.images.surfaces().next().is_none());
    }

    #[test]
    fn dense_code_keeps_its_full_fill_and_fancy_chrome_during_history_paging() {
        let screen = Size {
            cols: 100,
            rows: 116,
            ..size()
        };
        let mut frontend = AttachmentPaint::new(screen);
        let [list, _, _] = crate::appearance::chat_backgrounds(&frontend.host).unwrap();
        crate::appearance::update_chat_theme(&mut frontend.theme, &frontend.host, Some(list));
        frontend.load_materials();
        let mut message = attachment_post(1, &[]).message;
        message.text = "```\nshort();\n```\n\n".repeat(90);
        message.text.push_str(&format!(
            "```rust\nshort_last();\n\n{}WRAP-END\n```\n\nProse after code.",
            "x".repeat(100)
        ));
        let mut chat = thread_with_posts(VecDeque::from([Entry::new(CopyAction::Save, message)]));
        frontend.paint(&mut chat);

        let (body, _) = history_body(chat.paint.history);
        let frame = &chat.paint.surface.frame;
        let line = |text| {
            (body.y..body.y + body.height)
                .find(|&y| rect_text(frame, row(body.x, y, body.width)).contains(text))
                .unwrap()
        };
        let short = line("short_last();");
        let wrapped = line("WRAP-END");
        let prose = line("Prose after code.");
        let right = body.x + body.width - 1;
        let edge = |y: u16| {
            frame.rows[usize::from(y)].cells[usize::from(right)]
                .style
                .background_source
        };
        assert_eq!(edge(prose), frontend.backgrounds[0]);
        assert_ne!(edge(short), edge(prose));
        for y in short - 1..=wrapped {
            assert_eq!(edge(y), edge(short));
        }

        let outer = chat
            .inlays()
            .iter()
            .find_map(|&(outer, _, _)| outer.contains(body.x, short).then_some(outer))
            .unwrap();
        let rim = outer.x + outer.width - 1;
        assert_eq!(
            frame.rows[usize::from(short)].cells[usize::from(rim)].text,
            " "
        );
        let [cw, ch] = [screen.cell_width, screen.cell_height];
        assert!(frontend.inlays.placements.iter().all(|p| {
            let x = p.col as u32 * cw + p.offset_x;
            let y = p.row as u32 * ch + p.offset_y;
            x + p.width <= u32::from(body.x) * cw
                || x >= u32::from(body.x + body.width) * cw
                || y + p.height <= u32::from(body.y) * ch
                || y >= u32::from(body.y + body.height) * ch
        }));
        chat.key(&key("PageUp"), false);
        frontend.paint(&mut chat);
        let anchored = chat.paint.start;
        let placements = frontend.inlays.placements.clone();
        chat.key(&key("PageUp"), false);
        frontend.paint(&mut chat);
        assert!(chat.paint.start < anchored);
        assert_eq!(frontend.inlays.placements, placements);
    }

    #[test]
    fn quote_rails_are_not_selectable_and_copy_preserves_logical_rows() {
        let paragraph = "Keep the words together after wrapping the quote in a narrow pane.";
        let mut message = attachment_post(1, &[]).message;
        message.text = format!("Before\n\n> {paragraph}\n>\n> > Nested.\n\nAfter");
        let mut chat = thread_with_posts(VecDeque::from([Entry::new(CopyAction::Save, message)]));
        let screen = Size {
            cols: 56,
            rows: 36,
            ..size()
        };
        paint_thread(&mut chat, screen, &Theme::default());
        let outer = chat.paint.outer;
        let (body, _) = history_body(chat.paint.history);
        let first = *chat.paint.rows.first().unwrap();
        let last = *chat.paint.rows.last().unwrap();
        let frame = &chat.paint.surface.frame;
        let quoted = chat
            .paint
            .rows
            .iter()
            .find(|r| frame.rows[usize::from(r.y)].cells[usize::from(body.x)].text == "▎")
            .unwrap()
            .y;
        assert!(!chat.begin_history_selection(outer, screen, outer.x + body.x, outer.y + quoted));
        assert!(chat.begin_history_selection(outer, screen, outer.x + first.x, outer.y + first.y));
        assert!(chat.drag_history_selection(
            outer,
            screen,
            outer.x + last.end - 1,
            outer.y + last.y,
            true
        ));
        chat.request_history_copy();
        assert_eq!(
            chat.take_history_copy(4096).unwrap().unwrap(),
            format!("Before\n\n> {paragraph}\n\n> Nested.\n\nAfter").as_bytes(),
        );
    }

    #[test]
    fn copying_nested_quote_lists_keeps_their_indent_at_eight_columns() {
        let mut message = attachment_post(1, &[]).message;
        message.text = "Before\n\n> > - a\n> >   - b\n\nAfter".into();
        let mut chat = thread_with_posts(VecDeque::from([Entry::new(CopyAction::Save, message)]));
        let screen = Size {
            cols: 12,
            rows: 25,
            ..size()
        };
        paint_thread(&mut chat, screen, &Theme::default());
        let outer = chat.paint.outer;
        assert_eq!(history_body(chat.paint.history).0.width, 8);

        let first = *chat.paint.rows.first().unwrap();
        let last = *chat.paint.rows.last().unwrap();
        assert!(chat.begin_history_selection(outer, screen, outer.x + first.x, outer.y + first.y));
        assert!(chat.drag_history_selection(
            outer,
            screen,
            outer.x + last.end - 1,
            outer.y + last.y,
            true
        ));
        chat.request_history_copy();
        assert_eq!(
            chat.take_history_copy(4096).unwrap().unwrap(),
            b"Before\n\n> - a\n>   - b\n\nAfter",
        );
    }

    #[test]
    fn copied_code_excludes_language_header_and_preserves_wrapped_indentation() {
        let body = "fn main() {\n    let label = \"Cafe\u{301} 界 with  two spaces and enough words to wrap across the channel\";\n\n    report(label);\n}";
        for cols in [56, 96] {
            let mut message = attachment_post(1, &[]).message;
            message.text = format!("```rust\n{body}\n```");
            let mut chat =
                thread_with_posts(VecDeque::from([Entry::new(CopyAction::Save, message)]));
            let screen = Size {
                cols,
                rows: 48,
                ..size()
            };
            let mut host = bkpr_tui_framework::ColorProbe {
                truecolor: true,
                ..Default::default()
            };
            host.feed(b"10;rgb:ffff/ffff/ffff");
            host.feed(b"11;rgb:0000/0000/0000");
            let mut theme = Theme::default();
            let [list, _, _] = crate::appearance::chat_backgrounds(&host).unwrap();
            crate::appearance::update_chat_theme(&mut theme, &host, Some(list));
            paint_thread(&mut chat, screen, &theme);
            let first = *chat.paint.rows.first().unwrap();
            let last = *chat.paint.rows.last().unwrap();
            let outer = chat.paint.outer;
            assert!(chat.begin_history_selection(
                outer,
                screen,
                outer.x + first.x,
                outer.y + first.y
            ));
            assert!(chat.drag_history_selection(
                outer,
                screen,
                outer.x + last.end - 1,
                outer.y + last.y,
                true
            ));
            chat.request_history_copy();
            assert_eq!(
                chat.take_history_copy(4096).unwrap().unwrap(),
                body.as_bytes()
            );
        }
    }
}
