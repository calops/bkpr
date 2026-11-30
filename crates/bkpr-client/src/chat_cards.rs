//! Presentation of immutable posted files. Identity comes from the selected history, not a row index.
use super::super::display_label;
use super::{Chat, Hit, Paint, chat_images, style_cells};
use crate::attachment_desktop;
use bkpr_protocol::{Frame, channels::*};
use bkpr_tui_framework::{Rect, Role, Theme, text, text_width, tile};
use std::cell::Cell;
use unicode_segmentation::UnicodeSegmentation;

const DOWNLOAD: tile::Action = tile::Action {
    name: "Download",
    icon: "\u{f01da}",
    enabled: true,
};
const OPEN: tile::Action = tile::Action {
    name: "Open",
    icon: "\u{f03cc}",
    enabled: true,
};

pub(super) struct FileLabel {
    lines: [String; 3],
    widths: (u16, u16),
    restriction: Option<&'static str>,
    actions: tile::Actions,
    preview: bool,
    clipped: Cell<(u16, [LineEnd; 3])>,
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
                    attachment_desktop::open_restriction(file, attachment.byte_len),
                )
            },
        );
        let icon = file_icon(name, mime);
        let mut header = String::with_capacity(icon.len() + 1 + name.len());
        header.push_str(icon);
        header.push(' ');
        super::super::push_display_label(&mut header, name.as_bytes());
        let lines = [
            header,
            display_label(mime.as_bytes()),
            FileSize(attachment.byte_len).to_string(),
        ];
        let columns = lines.iter().map(|line| text_width(line)).max().unwrap_or(0);
        let columns = u16::try_from(columns).unwrap_or(u16::MAX);
        let actions = tile::Actions::new(
            DOWNLOAD,
            Some(tile::Action {
                enabled: restriction.is_none(),
                ..OPEN
            }),
        );
        let preview = attachment.may_have_thumbnail();
        let minimum = actions.width();
        let width = |columns: u16| tile::Dimensions::card(columns.max(minimum), preview).width;
        Self {
            lines,
            widths: (width(columns.min(24)), width(columns)),
            restriction,
            actions,
            preview,
            clipped: Cell::default(),
        }
    }

    pub(super) fn widths(&self) -> (u16, u16) {
        self.widths
    }

    fn paint(&self, paint: &mut Paint, layout: tile::Layout, revealed: bool, theme: &Theme) {
        let width = layout.text_width();
        if width == 0 {
            return;
        }
        let (cached_width, mut ends) = self.clipped.get();
        if cached_width != width {
            ends = self.lines.each_ref().map(|line| {
                let end = LineEnd::prefix(line, width);
                if end.byte < line.len() && end.columns == width {
                    LineEnd::prefix(line, width - 1)
                } else {
                    end
                }
            });
            self.clipped.set((width, ends));
        }
        let frame = &mut paint.surface.frame;
        for (i, ((line, end), role)) in self
            .lines
            .iter()
            .zip(ends)
            .zip([Role::Info, Role::Muted, Role::Secondary])
            .enumerate()
        {
            if revealed && i != 0 {
                break;
            }
            let Some(Rect { x, y, .. }) = layout.text_row(i) else {
                continue;
            };
            text(frame, x, y, &line[..end.byte], false);
            let truncated = end.byte < line.len();
            if truncated {
                text(frame, x + end.columns, y, "…", false);
            }
            style_cells(
                frame,
                x,
                y,
                end.columns + u16::from(truncated),
                theme.style(role),
                None,
            );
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
    let essence = mime.split(';').next().unwrap_or(mime).trim();
    let family = essence.split('/').next().unwrap_or(essence);
    if family.eq_ignore_ascii_case("image")
        || (essence.eq_ignore_ascii_case("application/octet-stream")
            && mime_guess::from_path(name)
                .first_raw()
                .is_some_and(|kind| kind.starts_with("image/")))
    {
        return "\u{f021f}"; // file-image
    }
    match essence {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app::chat) struct CardKey {
    pub(super) sequence: u64,
    pub(super) slot: usize,
}

pub(super) struct PaintedCard {
    key: CardKey,
    layout: tile::Layout,
    restriction: Option<&'static str>,
}

#[derive(Default)]
pub(super) struct Cards {
    pub(super) visible: Vec<PaintedCard>,
    pub(super) focus: Option<(CardKey, usize)>,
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
        self.focus = focus;
    }

    pub(super) fn hovered(&self, pointer: Option<(u16, u16)>) -> Option<CardKey> {
        let (x, y) = pointer?;
        self.visible
            .iter()
            .find(|c| c.layout.outer().contains(x, y))
            .map(|c| c.key)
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
            );
        }
    }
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
    theme: &Theme,
    graphics: bool,
) {
    let area = paint.history;
    let Some(layout) = tile::Layout::new(dim, (x, y), area, label.actions, label.preview) else {
        return;
    };
    let focused = paint
        .cards
        .focus
        .filter(|(target, i)| *target == key && layout.action(*i).is_some())
        .map(|(_, i)| i);
    let interaction = tile::Interaction {
        pointer: paint.button_pointer,
        focused,
        pressed: None,
    };
    let revealed = interaction.revealed(layout);
    paint.target(layout.outer(), Hit::File(key));
    if graphics && let Some(((left, top), body)) = layout.preview() {
        wanted.push(file.id.clone());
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
        restriction: label.restriction,
    });
    label.paint(paint, layout, revealed, theme);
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

    pub(in crate::app::chat) fn focused_file_action(
        &self,
    ) -> Option<(&'static str, Option<&'static str>)> {
        let (key, index) = self.paint.cards.focus?;
        let card = self.paint.cards.visible.iter().find(|c| c.key == key)?;
        card.layout.action(index)?;
        Some((
            if index == 0 { DOWNLOAD.name } else { OPEN.name },
            card.restriction,
        ))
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
                tile::Dimensions {
                    width: area.width,
                    height: tile::Dimensions::HEIGHT,
                },
                area.x,
                y,
                &self.theme,
                false,
            );
        }

        fn labels(&self) -> Vec<String> {
            let layout = self.paint.cards.visible[0].layout;
            (0..3)
                .map(|i| {
                    let row = layout.text_row(i).unwrap();
                    self.paint.surface.frame.rows[usize::from(row.y)].cells
                        [usize::from(row.x)..usize::from(row.x + row.width)]
                        .iter()
                        .map(|cell| cell.text.as_str())
                        .collect::<String>()
                        .trim_end()
                        .into()
                })
                .collect()
        }
    }

    #[test]
    fn hover_replaces_only_the_two_detail_rows_without_moving_targets() {
        let mut fixture = Fixture::new(30);
        let top = 2;
        let file = attachment("résumé.pdf", "/private/temp/snapshot");
        let label = FileLabel::new(&file);
        let area = fixture.paint.history;
        fixture.draw(KEY, top, &file, &label);
        let idle = fixture.paint.cards.visible[0].layout;
        let expected = ["\u{f0226} résumé.pdf", "application/pdf", "113 B"];
        assert_eq!(fixture.labels(), expected);
        let download = idle.action(0).unwrap();
        let open = idle.action(1).unwrap();
        assert!(!fixture.paint.has_hit(Hit::FileAction(KEY, 0)));

        fixture.reset_frame();
        fixture.paint.button_pointer = Some((idle.outer().x, idle.outer().y));
        let next = top as u16 + tile::Dimensions::HEIGHT;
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
        assert_eq!(fixture.labels(), [expected[0], "", ""]);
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
    fn adjacent_png_and_jpeg_only_request_the_png() {
        let mut fixture = Fixture::new(72);
        let mut wanted = Vec::new();
        let mut cache = chat_images::Cache::default();
        let channel = ChannelId("gallery".into());
        for (slot, (name, mime)) in [("diagram.png", "image/png"), ("photo.jpg", "image/jpeg")]
            .into_iter()
            .enumerate()
        {
            let mut file = attachment(name, "/private/snapshot");
            file.id = AttachmentId(name.into());
            file.file.as_mut().unwrap().mime_type = mime.into();
            paint_content(
                &mut fixture.paint,
                &mut cache,
                &mut wanted,
                &channel,
                &file,
                &FileLabel::new(&file),
                CardKey { slot, ..KEY },
                tile::Dimensions {
                    width: 29,
                    height: tile::Dimensions::HEIGHT,
                },
                2 + slot as u16 * 30,
                2,
                &fixture.theme,
                true,
            );
        }
        assert_eq!(wanted, [AttachmentId("diagram.png".into())]);
        assert!(fixture.paint.cards.visible[0].layout.preview().is_some());
        assert!(fixture.paint.cards.visible[1].layout.preview().is_none());
    }

    #[test]
    fn keyboard_traversal_preserves_card_identity_in_a_shared_row() {
        let mut fixture = Fixture::new(64);
        let file = attachment("report.pdf", "/private/snapshot");
        let label = FileLabel::new(&file);
        let other = CardKey { slot: 1, ..KEY };
        let draw = |f: &mut Fixture| {
            f.draw(KEY, 2, &file, &label);
            f.paint.history.x += 30;
            f.paint.history.width -= 30;
            f.draw(other, 2, &file, &label);
            f.paint.history.x -= 30;
            f.paint.history.width += 30;
        };
        draw(&mut fixture);
        for target in [(KEY, 0), (KEY, 1), (other, 0), (other, 1)] {
            assert_eq!(fixture.paint.cards.next(true), Some(target));
            fixture.paint.cards.set_focus(Some(target));
            fixture.reset_frame();
            draw(&mut fixture);
            assert!(fixture.paint.has_hit(Hit::FileAction(target.0, target.1)));
        }
        fixture.reset_frame();
        fixture.draw(KEY, 2, &file, &label);
        assert!(fixture.paint.cards.discard_hidden_focus());
    }
}
