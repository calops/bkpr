//! Presentation of immutable posted files. Identity comes from the selected history, not a row index.
use super::super::display_label;
use super::{Chat, Hit, Paint, chat_images, style_cells};
use crate::attachment_desktop;
use bkpr_protocol::{Frame, channels::*};
use bkpr_tui_framework::{Rect, Role, Theme, text, text_width, tile};
use std::{cell::RefCell, io::Write as _, ops::Range};
use unicode_segmentation::UnicodeSegmentation;

const DOWNLOAD: tile::Action = tile::Action {
    name: "Download",
    icon: "\u{f01da}",
};
const OPEN: tile::Action = tile::Action {
    name: "Open",
    icon: "\u{f03cc}",
};

const STACKED_LABEL_ROWS: u16 = 4;
const SIDE_LABEL_MIN_COLUMNS: u16 = 12;

pub(super) struct FileLabel {
    name: String,
    path: Option<String>,
    metadata: String,
    icon: &'static str,
    restriction: Option<&'static str>,
    actions: tile::Actions,
    preview: bool,
    layout: RefCell<Option<LabelLayout>>,
}

impl FileLabel {
    pub(super) fn new(attachment: &AttachmentDescriptor) -> Self {
        let file = attachment.file.as_ref();
        let (name, mime, restriction) = file.map_or_else(
            || {
                (
                    attachment
                        .alt_text
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("image.png"),
                    "image/png",
                    (attachment.media_type != AttachmentMediaType::Png)
                        .then_some("Download only: unknown format"),
                )
            },
            |file| {
                (
                    file.display_name.as_str(),
                    file.mime_type.as_str(),
                    if file.download_only {
                        Some("Download only: restricted file")
                    } else {
                        attachment_desktop::open_restriction(
                            &file.display_name,
                            &file.mime_type,
                            attachment.byte_len,
                        )
                    },
                )
            },
        );
        Self {
            name: display_label(name.as_bytes()),
            path: file.map(|f| display_label(f.host_path.as_os_str().as_encoded_bytes())),
            metadata: format!(
                "{} · {}",
                display_label(mime.as_bytes()),
                FileSize(attachment.byte_len)
            ),
            icon: file_icon(name, mime),
            restriction,
            actions: tile::Actions::new(DOWNLOAD, restriction.is_none().then_some(OPEN)),
            preview: attachment.may_have_thumbnail(),
            layout: RefCell::new(None),
        }
    }
}

struct FileSize(u32);

impl std::fmt::Display for FileSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bytes = self.0;
        if bytes < 1024 {
            return write!(f, "{bytes} B");
        }
        let (scale, unit) = if bytes >= 1 << 30 {
            (1 << 30, "GiB")
        } else if bytes >= 1 << 20 {
            (1 << 20, "MiB")
        } else {
            (1024, "KiB")
        };
        write!(f, "{:.1} {unit}", f64::from(bytes) / f64::from(scale))
    }
}

fn file_icon(name: &str, mime: &str) -> &'static str {
    match mime {
        "application/pdf" => "\u{f0226}", // file-pdf-box
        "application/zip"
        | "application/gzip"
        | "application/x-tar"
        | "application/x-bzip2"
        | "application/x-xz"
        | "application/x-7z-compressed"
        | "application/vnd.rar"
        | "application/x-rar-compressed"
        | "application/zstd" => "\u{f06eb}", // folder-zip
        "text/markdown" | "text/x-markdown" => "\u{f0354}", // language-markdown
        "application/json" | "application/xml" | "text/html" => "\u{f022e}", // file-code
        _ if mime.starts_with("image/") => "\u{f021f}", // file-image
        _ if mime.starts_with("audio/") => "\u{f0223}", // file-music
        _ if mime.starts_with("video/") => "\u{f022b}", // file-video
        _ if mime.starts_with("text/") => "\u{f0219}", // file-document
        _ if std::path::Path::new(name)
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|s| {
                ["zip", "rar", "7z", "tar", "gz", "bz2", "xz", "zst"]
                    .iter()
                    .any(|ext| s.eq_ignore_ascii_case(ext))
            }) =>
        {
            "\u{f06eb}"
        }
        _ => "\u{f0214}", // file
    }
}

#[derive(Clone, Copy, Default)]
struct LineEnd {
    byte: usize,
    columns: u16,
}

impl LineEnd {
    fn prefix(value: &str, columns: u16) -> Self {
        let mut end = Self::default();
        for (byte, glyph) in value.grapheme_indices(true) {
            let advance = text_width(glyph);
            if usize::from(end.columns) + advance > usize::from(columns) {
                break;
            }
            end = Self {
                byte: byte + glyph.len(),
                columns: end.columns + advance as u16,
            };
        }
        end
    }
}

struct Wrapped {
    escaped: Option<String>,
    ends: Vec<LineEnd>,
}

impl Wrapped {
    fn new(value: &str, columns: u16) -> Self {
        let mut ends = Vec::new();
        let escaped = if Self::wrap(value, columns, &mut ends) {
            None
        } else {
            // A grapheme that cannot be painted in this width still has a readable,
            // lossless representation. Other graphemes are never split or trimmed.
            let mut printable = String::with_capacity(value.len());
            for glyph in value.graphemes(true) {
                if (1..=usize::from(columns)).contains(&text_width(glyph)) {
                    printable.push_str(glyph);
                } else {
                    printable.extend(glyph.chars().flat_map(char::escape_unicode));
                }
            }
            ends.clear();
            let wrapped = Self::wrap(&printable, columns, &mut ends);
            debug_assert!(wrapped);
            Some(printable)
        };
        Self { escaped, ends }
    }

    fn wrap(value: &str, columns: u16, ends: &mut Vec<LineEnd>) -> bool {
        let mut used = 0;
        for (byte, glyph) in value.grapheme_indices(true) {
            let advance = text_width(glyph);
            if advance == 0 || advance > usize::from(columns) {
                return false;
            }
            let advance = advance as u16;
            if advance > columns - used {
                ends.push(LineEnd {
                    byte,
                    columns: used,
                });
                used = 0;
            }
            used += advance;
        }
        if used != 0 {
            ends.push(LineEnd {
                byte: value.len(),
                columns: used,
            });
        }
        true
    }

    fn line<'a>(&'a self, value: &'a str, index: usize) -> (&'a str, u16) {
        let value = self.escaped.as_deref().unwrap_or(value);
        let end = self.ends[index];
        let start = if index == 0 {
            0
        } else {
            self.ends[index - 1].byte
        };
        (&value[start..end.byte], end.columns)
    }
}

struct DetailPage {
    name: Range<usize>,
    path: Range<usize>,
}

struct Details {
    host: String,
    path: String,
    path_lines: Wrapped,
    rows: usize,
    pages: Vec<DetailPage>,
}

impl Details {
    fn paginate(&mut self, name_lines: usize, rows: usize) {
        self.pages.clear();
        self.rows = rows;
        let (mut name, mut path) = (0, 0);
        let path_lines = self.path_lines.ends.len();
        loop {
            let (name_left, path_left) = (name_lines - name, path_lines - path);
            let repeat_name = name == 1 && name_lines == 1 && rows > 1;
            let start = if repeat_name { 0 } else { name };
            let name_count = if repeat_name {
                1
            } else {
                name_left.min(rows - usize::from(path_left > 0 && rows > 1))
            };
            let path_count = path_left.min(rows - name_count);
            self.pages.push(DetailPage {
                name: start..start + name_count,
                path: path..path + path_count,
            });
            name = start + name_count;
            path += path_count;
            if (name, path) == (name_lines, path_lines) {
                break;
            }
        }
    }
}

struct LabelLayout {
    columns: u16,
    name: Wrapped,
    metadata: LineEnd,
    details: Option<Details>,
}

impl LabelLayout {
    fn new(label: &FileLabel, columns: u16) -> Self {
        Self {
            columns,
            name: Wrapped::new(&label.name, columns),
            metadata: LineEnd::prefix(&label.metadata, columns),
            details: None,
        }
    }

    fn prepare_details(&mut self, path: Option<&str>, host: &str, rows: usize) {
        if self
            .details
            .as_ref()
            .is_none_or(|details| path.is_some() && details.host != host)
        {
            let qualified = path.map_or_else(String::new, |path| format!("{host}:{path}"));
            self.details = Some(Details {
                host: if path.is_some() {
                    host.to_owned()
                } else {
                    String::new()
                },
                path_lines: Wrapped::new(&qualified, self.columns),
                path: qualified,
                rows: 0,
                pages: Vec::new(),
            });
        }
        let details = self.details.as_mut().expect("initialized above");
        if details.rows != rows {
            details.paginate(self.name.ends.len(), rows);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app::chat) struct CardKey {
    pub(super) sequence: u64,
    pub(super) slot: usize,
}

pub(super) struct PaintedCard {
    key: CardKey,
    layout: tile::Layout,
    idle_icon: Option<&'static str>,
}

#[derive(Default)]
pub(super) struct Cards {
    pub(super) visible: Vec<PaintedCard>,
    pub(super) focus: Option<(CardKey, usize)>,
    detail_page: usize,
    last_page: usize,
    chrome: tile::Chrome,
}

impl Cards {
    pub(super) fn clear(&mut self) {
        self.set_focus(None);
        self.visible.clear();
    }

    pub(super) fn discard_hidden_focus(&mut self) -> bool {
        if self.focus.is_some_and(|(key, i)| {
            !self
                .visible
                .iter()
                .any(|card| card.key == key && card.layout.action(i).is_some())
        }) {
            self.set_focus(None);
            true
        } else {
            false
        }
    }

    fn set_focus(&mut self, focus: Option<(CardKey, usize)>) {
        if self.focus.map(|(key, _)| key) != focus.map(|(key, _)| key) {
            self.detail_page = 0;
            self.last_page = 0;
        }
        self.focus = focus;
    }

    fn page_details(&mut self, forward: bool) -> bool {
        let requested = self
            .detail_page
            .saturating_add_signed(if forward { 1 } else { -1 })
            .min(self.last_page);
        let changed = requested != self.detail_page;
        self.detail_page = requested;
        changed
    }

    pub(super) fn hovered(&self, pointer: Option<(u16, u16)>) -> Option<(CardKey, Option<usize>)> {
        let (x, y) = pointer?;
        self.visible
            .iter()
            .find(|c| c.layout.outer().contains(x, y))
            .map(|c| (c.key, c.layout.action_at(x, y)))
    }

    fn next(&self, forward: bool) -> Option<(CardKey, usize)> {
        let start = self
            .focus
            .and_then(|(key, _)| self.visible.iter().position(|c| c.key == key));
        let count = self.visible.len();
        for step in 0..=count {
            if count == 0 {
                break;
            }
            let index = if forward {
                (start.unwrap_or(0) + step) % count
            } else {
                (start.unwrap_or(count - 1) + count - step) % count
            };
            let card = &self.visible[index];
            let current = self
                .focus
                .filter(|_| step == 0 && start.is_some())
                .map(|(_, i)| i);
            if let Some(i) = card.layout.navigate(current, forward) {
                return Some((card.key, i));
            }
        }
        None
    }

    pub(super) fn chrome(
        &mut self,
        cells: &mut Frame,
        effects: &mut Frame,
        theme: &Theme,
        graphics: &crate::chrome_graphics::ChromeGraphics,
        pointer: Option<(u16, u16)>,
        press: Option<(Rect, Hit)>,
    ) {
        for (index, card) in self.visible.iter().enumerate() {
            let interaction = tile::Interaction {
                pointer,
                focused: self
                    .focus
                    .filter(|(key, _)| *key == card.key)
                    .map(|(_, i)| i),
                pressed: press.and_then(|(_, hit)| match hit {
                    Hit::FileAction(key, i) if key == card.key => Some(i),
                    _ => None,
                }),
            };
            let fancy =
                graphics.tile_materials(effects, 1_000_000 + index as u32 * tile::PLACEMENT_IDS);
            self.chrome.paint(
                cells,
                card.layout,
                theme.style(Role::Muted),
                theme.style(Role::Accent),
                interaction,
                fancy,
                card.idle_icon,
            );
        }
    }
}

fn stacked(dim: tile::Dimensions, width: u16) -> bool {
    width.saturating_sub(dim.width) <= SIDE_LABEL_MIN_COLUMNS
}

pub(super) fn rows(dim: tile::Dimensions, width: u16) -> u16 {
    dim.height
        + 1
        + if stacked(dim, width) {
            STACKED_LABEL_ROWS
        } else {
            0
        }
}

struct LabelArea {
    x: u16,
    y: i32,
    columns: u16,
    rows: u16,
}

struct DetailView {
    caption: &'static str,
    focus_page: Option<usize>,
}

impl LabelArea {
    fn new(dim: tile::Dimensions, x: u16, y: i32, width: u16) -> Self {
        if stacked(dim, width) {
            Self {
                x,
                y: y + i32::from(dim.height),
                columns: width,
                rows: STACKED_LABEL_ROWS,
            }
        } else {
            Self {
                x: x + dim.width + 1,
                y,
                columns: width - dim.width - 1,
                rows: dim.height,
            }
        }
    }

    fn paint(
        mut self,
        paint: &mut Paint,
        label: &FileLabel,
        theme: &Theme,
        host: &str,
        view: Option<DetailView>,
    ) -> (usize, usize) {
        let history = paint.history;
        let history_rows = i32::from(history.y)..i32::from(history.y) + i32::from(history.height);
        if view.is_some() {
            // Page through the rows that can actually be seen at a scroll edge.
            let end = (self.y + i32::from(self.rows)).min(history_rows.end);
            self.y = self.y.max(history_rows.start);
            self.rows = end.saturating_sub(self.y).max(0) as u16;
        }
        if self.columns == 0 || self.rows == 0 {
            return (0, 0);
        }
        let mut cache = label.layout.borrow_mut();
        if cache
            .as_ref()
            .is_none_or(|layout| layout.columns != self.columns)
        {
            *cache = Some(LabelLayout::new(label, self.columns));
        }
        let layout = cache.as_mut().expect("initialized above");
        let mut draw = |offset: usize, indent: u16, role: Role, content: (&str, u16)| {
            debug_assert!(offset < usize::from(self.rows));
            let y = self.y + offset as i32;
            if content.1 != 0 && history_rows.contains(&y) {
                debug_assert!(indent + content.1 <= self.columns);
                let frame = &mut paint.surface.frame;
                let (x, y) = (self.x + indent, y as u16);
                text(frame, x, y, content.0, false);
                style_cells(frame, x, y, content.1, theme.style(role), None);
            }
        };
        let metadata = (
            &label.metadata[..layout.metadata.byte],
            layout.metadata.columns,
        );
        let Some(view) = view else {
            if !layout.name.ends.is_empty() {
                draw(0, 0, Role::Info, layout.name.line(&label.name, 0));
            }
            if self.rows > 1 {
                draw(1, 0, Role::Muted, metadata);
            }
            return (0, 0);
        };
        let controls = match self.rows {
            1 => 0,
            2 | 3 => 1,
            _ => 2,
        };
        let data_rows = usize::from(self.rows - controls);
        layout.prepare_details(label.path.as_deref(), host, data_rows);
        let details = layout.details.as_ref().expect("prepared above");
        let last_page = details.pages.len() - 1;
        let page = view.focus_page.unwrap_or(0).min(last_page);
        let lines = &details.pages[page];
        let mut offset = 0;
        for index in lines.name.clone() {
            let part = layout.name.line(&label.name, index);
            draw(offset, 0, Role::Info, part);
            if controls == 1
                && offset == 0
                && part.1.saturating_add(metadata.1).saturating_add(2) <= self.columns
            {
                draw(offset, self.columns - metadata.1, Role::Muted, metadata);
            }
            offset += 1;
        }
        let caption = LineEnd::prefix(view.caption, self.columns);
        let caption = (&view.caption[..caption.byte], caption.columns);
        for (content, role) in [(metadata, Role::Muted), (caption, Role::Accent)]
            .into_iter()
            .skip(2 - usize::from(controls))
        {
            let with_hint = last_page != 0 && (role == Role::Muted || controls == 1);
            let mut buffer = [0; 64];
            let spare = self.columns.saturating_sub(content.1.saturating_add(1));
            if with_hint && (role == Role::Muted || spare > 0) {
                let width = if spare == 0 { self.columns } else { spare };
                let hint = page_hint(
                    &mut buffer,
                    width,
                    page,
                    last_page,
                    view.focus_page.is_some(),
                );
                let indent = self.columns - hint.1;
                if content.1 < indent {
                    draw(offset, 0, role, content);
                }
                draw(offset, indent, Role::Accent, hint);
            } else {
                draw(offset, 0, role, content);
            }
            offset += 1;
        }
        for index in lines.path.clone() {
            draw(
                offset,
                0,
                Role::Secondary,
                details.path_lines.line(&details.path, index),
            );
            offset += 1;
        }
        (page, last_page)
    }
}

fn page_hint(
    buffer: &mut [u8; 64],
    columns: u16,
    page: usize,
    last_page: usize,
    focused: bool,
) -> (&str, u16) {
    let (key, arrow) = if page < last_page {
        ("PgDn", "↓")
    } else {
        ("PgUp", "↑")
    };
    let instruction = if !focused {
        "Click tile, PgDn"
    } else if page != 0 && page < last_page {
        "PgUp/PgDn"
    } else {
        key
    };
    for suffix in [instruction, key] {
        let mut remaining = buffer.as_mut_slice();
        write!(remaining, "{}/{} {suffix}", page + 1, last_page + 1)
            .expect("page numbers and hint fit the buffer");
        let len = 64 - remaining.len();
        if len <= usize::from(columns) {
            return (
                std::str::from_utf8(&buffer[..len]).expect("ASCII hint"),
                len as u16,
            );
        }
    }
    if columns >= 4 { (key, 4) } else { (arrow, 1) }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_content(
    paint: &mut Paint,
    images: &mut chat_images::Cache,
    wanted: &mut Vec<AttachmentId>,
    channel: &ChannelId,
    file: &AttachmentDescriptor,
    label: &FileLabel,
    key: CardKey,
    dim: tile::Dimensions,
    x: u16,
    y: i32,
    width: u16,
    theme: &Theme,
    graphics: bool,
    host: &str,
) {
    let area = paint.history;
    let layout = tile::Layout::new((x, y), area, label.actions);
    let focused = paint
        .cards
        .focus
        .filter(|(target, i)| {
            *target == key && layout.is_some_and(|layout| layout.action(*i).is_some())
        })
        .map(|(_, i)| i);
    let interaction = tile::Interaction {
        pointer: paint.button_pointer,
        focused,
        pressed: None,
    };
    let revealed = layout.is_some_and(|layout| interaction.revealed(layout));
    if let Some(layout) = layout {
        paint.target(layout.outer(), Hit::File(key));
        let (left, top) = layout.body_origin();
        let body = layout.body_dimensions();
        let prior = paint.images.placements.len();
        if graphics && label.preview {
            wanted.push(file.id.clone());
            if !revealed {
                images.append(
                    &mut paint.images,
                    channel,
                    &file.id,
                    chat_images::PreviewArea {
                        col: left - area.x,
                        row: top - i32::from(area.y),
                        columns: body.width,
                        rows: body.height,
                    },
                );
            }
        }
        if revealed {
            for index in 0..2 {
                if let Some(rect) = layout.action(index) {
                    paint.target(rect, Hit::FileAction(key, index));
                }
            }
        }
        paint.cards.visible.push(PaintedCard {
            key,
            layout,
            idle_icon: (paint.images.placements.len() == prior).then_some(label.icon),
        });
    }
    let view = revealed.then(|| {
        let selected = focused.or_else(|| {
            let (px, py) = interaction.pointer?;
            layout?.action_at(px, py)
        });
        let caption = label
            .restriction
            .or_else(|| selected.and_then(|index| label.actions.name(index)))
            .unwrap_or("Download · Open");
        DetailView {
            caption,
            focus_page: focused.map(|_| paint.cards.detail_page),
        }
    });
    let (page, last_page) = LabelArea::new(dim, x, y, width).paint(paint, label, theme, host, view);
    if focused.is_some() {
        paint.cards.detail_page = page;
        paint.cards.last_page = last_page;
    }
}

impl Chat {
    pub(in crate::app::chat) fn focus_card(&mut self, key: CardKey) {
        if let Some(card) = self.paint.cards.visible.iter().find(|c| c.key == key)
            && let Some(index) = card.layout.navigate(None, true)
        {
            self.paint.cards.set_focus(Some((key, index)));
            self.redraw();
        }
    }

    pub(in crate::app::chat) fn page_file_details(&mut self, forward: bool) {
        if self.paint.cards.page_details(forward) {
            self.redraw();
        }
    }

    pub(in crate::app::chat) fn files_visible(&self) -> bool {
        self.paint.cards.next(true).is_some()
    }
    pub(in crate::app::chat) fn file_focused(&self) -> bool {
        self.paint.cards.focus.is_some()
    }
    pub(in crate::app::chat) fn focus_file(&mut self, forward: bool) {
        let next = self.paint.cards.next(forward);
        self.paint.cards.set_focus(next);
        self.redraw();
    }
    pub(in crate::app::chat) fn blur_file(&mut self) {
        if self.paint.cards.focus.is_some() {
            self.paint.cards.set_focus(None);
            self.redraw();
        }
    }
    pub(in crate::app::chat) fn activate_focused_file(&mut self) -> super::super::Effect {
        self.paint
            .cards
            .focus
            .map_or(super::super::Effect::None, |(key, i)| {
                self.activate_file(key, i)
            })
    }
    pub(super) fn activate_file(&mut self, key: CardKey, action: usize) -> super::super::Effect {
        let Some(active) = &self.active else {
            return super::super::Effect::None;
        };
        if !self.paint.has_hit(Hit::FileAction(key, action)) {
            return super::super::Effect::None;
        }
        let Some(entry) = active
            .history
            .entries
            .iter()
            .find(|entry| entry.sequence() == key.sequence)
        else {
            return super::super::Effect::None;
        };
        let Some(file) = entry.message.attachments.get(key.slot) else {
            return super::super::Effect::None;
        };
        let channel = active.id.clone();
        let file = file.clone();
        if action == 0 {
            self.choose_download_path(channel, file);
            super::super::Effect::None
        } else {
            self.file_job(channel, file, attachment_desktop::Action::Open)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::Size;
    use bkpr_tui_framework::{ThemeStyles, UiSurface, default_style};

    const KEY: CardKey = CardKey {
        sequence: 42,
        slot: 0,
    };
    const HOST: &str = "ssh";
    const SIZE: Size = Size {
        cols: 80,
        rows: 28,
        cell_width: 8,
        cell_height: 16,
    };

    fn attachment(name: &str, path: &str) -> AttachmentDescriptor {
        AttachmentDescriptor {
            id: AttachmentId("fixture-file".into()),
            media_type: AttachmentMediaType::File,
            alt_text: Some("Not the file's name".into()),
            byte_len: 113,
            file: Some(AttachmentFile {
                session_id: "fixture-session".into(),
                host_path: path.into(),
                display_name: name.into(),
                mime_type: "application/pdf".into(),
                sha256: "0".repeat(64),
                download_only: false,
            }),
        }
    }

    fn theme() -> Theme {
        let mut theme = Theme::default();
        theme.update(&Default::default(), 0, |_| ThemeStyles {
            base: std::array::from_fn(|index| {
                let mut style = default_style();
                style.foreground = [index as u8, 0, 0];
                style
            }),
            selected: std::array::from_fn(|_| default_style()),
            panel: std::array::from_fn(|_| default_style()),
        });
        theme
    }

    struct Fixture {
        paint: Paint,
        theme: Theme,
        dim: tile::Dimensions,
    }

    impl Fixture {
        fn new(width: u16) -> Self {
            Self {
                paint: Paint {
                    history: Rect {
                        x: 2,
                        y: 2,
                        width,
                        height: 23,
                    },
                    surface: UiSurface::new(SIZE),
                    ..Paint::default()
                },
                theme: theme(),
                dim: tile::Dimensions::COMPACT,
            }
        }

        fn reset_frame(&mut self) {
            self.paint.surface = UiSurface::new(SIZE);
            self.paint.cards.visible.clear();
            self.paint.hits.clear();
        }

        fn draw(&mut self, key: CardKey, y: i32, file: &AttachmentDescriptor, label: &FileLabel) {
            let area = self.paint.history;
            paint_content(
                &mut self.paint,
                &mut chat_images::Cache::default(),
                &mut Vec::new(),
                &ChannelId("fixture-channel".into()),
                file,
                label,
                key,
                self.dim,
                area.x,
                y,
                area.width,
                &self.theme,
                false,
                HOST,
            );
        }

        fn labels(&self, y: i32) -> Vec<String> {
            let area = self.paint.history;
            let label = LabelArea::new(self.dim, area.x, y, area.width);
            (label.y..label.y + i32::from(label.rows))
                .map(|y| {
                    self.paint.surface.frame.rows[y as usize].cells
                        [usize::from(label.x)..usize::from(label.x + label.columns)]
                        .iter()
                        .map(|cell| cell.text.as_str())
                        .collect::<String>()
                        .trim_end()
                        .into()
                })
                .collect()
        }

        fn role_text(&self, role: Role) -> String {
            self.paint
                .surface
                .frame
                .rows
                .iter()
                .flat_map(|row| &row.cells)
                .filter(|cell| &cell.style == self.theme.style(role))
                .map(|cell| cell.text.as_str())
                .collect()
        }
    }

    #[test]
    fn narrow_hover_keeps_action_hits_and_reserved_label_rows() {
        let mut fixture = Fixture::new(8);
        let top = 2;
        let file = attachment(
            "abcd e\u{301}👩‍🔬  unusually long name.pdf",
            "/srv/snapshots/long.pdf",
        );
        let label = FileLabel::new(&file);
        let area = fixture.paint.history;
        fixture.draw(KEY, top, &file, &label);
        let idle = fixture.paint.cards.visible[0].layout;
        assert_eq!(fixture.labels(top)[0], "abcd e\u{301}👩‍🔬");
        let download = idle.action(0).unwrap();
        let open = idle.action(1).unwrap();
        assert!(!fixture.paint.has_hit(Hit::FileAction(KEY, 0)));

        fixture.reset_frame();
        fixture.paint.button_pointer = Some((idle.outer().x, idle.outer().y));
        let next = top as u16 + rows(fixture.dim, area.width);
        text(
            &mut fixture.paint.surface.frame,
            area.x,
            next,
            "next",
            false,
        );
        text(
            &mut fixture.paint.surface.frame,
            area.x + area.width,
            next - 1,
            "right",
            false,
        );
        fixture.draw(KEY, top, &file, &label);
        let hover = fixture.paint.cards.visible[0].layout;
        assert_eq!(hover.outer(), idle.outer());
        assert_eq!(hover.action(0), Some(download));
        assert_eq!(hover.action(1), Some(open));
        assert_eq!(
            fixture.paint.button_at((download.x, download.y)),
            Some((download, Hit::FileAction(KEY, 0)))
        );
        assert_eq!(
            fixture.paint.button_at((open.x, open.y)),
            Some((open, Hit::FileAction(KEY, 1)))
        );
        let labels = fixture.labels(top);
        assert_eq!(labels[0], "abcd e\u{301}👩‍🔬");
        assert!(labels[1].contains("PgDn"));
        assert_eq!(labels[2], "Download");
        assert_eq!(labels[3], "ssh:/srv");
        let cells = &fixture.paint.surface.frame.rows;
        assert_eq!(
            cells[usize::from(next)].cells[usize::from(area.x)].text,
            "n"
        );
        assert_eq!(
            cells[usize::from(next - 1)].cells[usize::from(area.x + area.width)].text,
            "r"
        );
    }

    #[test]
    fn keyboard_detail_pages_preserve_graphemes_spaces_and_card_identity() {
        let mut fixture = Fixture::new(12);
        let top = 2;
        let name = "abcd e\u{301}👩‍🔬  密集な名前 — end.pdf";
        let path = "/srv/a long 👩‍🔬 path/é  終わり.pdf";
        let file = attachment(name, path);
        let label = FileLabel::new(&file);
        fixture.draw(KEY, top, &file, &label);
        let focus = fixture.paint.cards.next(true);
        assert_eq!(focus, Some((KEY, 0)));
        fixture.paint.cards.set_focus(focus);
        assert!(!fixture.paint.cards.page_details(false));

        let (mut painted_name, mut painted_path) = (String::new(), String::new());
        loop {
            fixture.reset_frame();
            fixture.draw(KEY, top, &file, &label);
            assert!(fixture.labels(top).iter().any(|line| line == DOWNLOAD.name));
            assert!(fixture.paint.has_hit(Hit::FileAction(KEY, 0)));
            painted_name.push_str(&fixture.role_text(Role::Info));
            painted_path.push_str(&fixture.role_text(Role::Secondary));
            if !fixture.paint.cards.page_details(true) {
                break;
            }
        }
        assert_eq!(painted_name, name);
        assert_eq!(painted_path, format!("{HOST}:{path}"));
        assert!(fixture.labels(top).iter().any(|line| line.contains("PgUp")));
        assert!(fixture.paint.cards.page_details(false));
        let page = fixture.paint.cards.detail_page;
        let focus = fixture.paint.cards.next(true);
        assert_eq!(focus, Some((KEY, 1)));
        fixture.paint.cards.set_focus(focus);
        assert_eq!(fixture.paint.cards.detail_page, page);
        fixture.reset_frame();
        fixture.draw(KEY, top, &file, &label);
        assert!(fixture.labels(top).iter().any(|line| line == OPEN.name));

        let other = CardKey { slot: 1, ..KEY };
        fixture.draw(other, top + i32::from(rows(fixture.dim, 12)), &file, &label);
        let focus = fixture.paint.cards.next(true);
        assert_eq!(focus, Some((other, 0)));
        fixture.paint.cards.set_focus(focus);
        assert_eq!(fixture.paint.cards.detail_page, 0);
        fixture.reset_frame();
        fixture.draw(KEY, top, &file, &label);
        assert!(fixture.paint.cards.discard_hidden_focus());
        assert!(fixture.paint.cards.focus.is_none());
    }

    #[test]
    fn fitting_labels_show_filename_path_metadata_and_verbatim_action_captions() {
        let mut fixture = Fixture::new(64);
        let top = 2;
        let file = attachment("real name.pdf", "/srv/real name.pdf");
        let label = FileLabel::new(&file);
        fixture.paint.button_pointer = Some((fixture.paint.history.x, top as u16));
        fixture.draw(KEY, top, &file, &label);
        let lines = fixture.labels(top);
        assert!(lines[0].starts_with("real name.pdf"));
        assert!(lines[0].ends_with("application/pdf · 113 B"));
        assert_eq!(lines[1], "Download · Open");
        assert_eq!(lines[2], "ssh:/srv/real name.pdf");
        assert!(!fixture.labels(top).iter().any(|line| line.contains("Pg")));
        fixture.reset_frame();
        fixture.paint.button_pointer = None;
        fixture.paint.cards.set_focus(Some((KEY, 1)));
        fixture.draw(KEY, top, &file, &label);
        assert_eq!(fixture.labels(top)[1], OPEN.name);
        assert!(!fixture.paint.cards.page_details(true));
    }

    #[test]
    fn single_column_preserves_unpaintable_graphemes_as_visible_escapes() {
        let file = attachment("🦀.pdf", "/a");
        let label = FileLabel::new(&file);
        let mut fixture = Fixture::new(1);
        let area = fixture.paint.history;
        let label_area = || LabelArea::new(fixture.dim, area.x, i32::from(area.y), area.width);
        let mut name = String::new();
        let mut page = 0;
        loop {
            fixture.paint.surface = UiSurface::new(SIZE);
            let (painted, last) = label_area().paint(
                &mut fixture.paint,
                &label,
                &fixture.theme,
                HOST,
                Some(DetailView {
                    caption: OPEN.name,
                    focus_page: Some(page),
                }),
            );
            assert_eq!(page, painted);
            name.push_str(&fixture.role_text(Role::Info));
            if page == last {
                assert!(fixture.role_text(Role::Accent).contains('↑'));
                break;
            }
            assert!(fixture.role_text(Role::Accent).contains('↓'));
            page += 1;
        }
        assert_eq!(name, r"\u{1f980}.pdf");
        assert_eq!(display_label(b"/a\n/\xff"), r"/a\n/\xff");
    }

    #[test]
    fn clipped_focused_labels_page_through_only_visible_history_rows() {
        let file = attachment("visible.pdf", "/long/path/to/visible.pdf");
        let label = FileLabel::new(&file);
        let mut fixture = Fixture::new(27);
        fixture.paint.history.y = 3;
        fixture.paint.history.height = 3;
        fixture.paint.cards.set_focus(Some((KEY, 0)));
        let (mut name, mut path) = (String::new(), String::new());
        loop {
            fixture.reset_frame();
            fixture.draw(KEY, 2, &file, &label);
            name.push_str(&fixture.role_text(Role::Info));
            path.push_str(&fixture.role_text(Role::Secondary));
            if !fixture.paint.cards.page_details(true) {
                break;
            }
        }
        assert_eq!(name, "visible.pdf");
        assert_eq!(path, "ssh:/long/path/to/visible.pdf");
    }
}
