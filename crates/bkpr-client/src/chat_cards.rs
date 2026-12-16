//! Presentation of immutable posted files. Identity comes from the selected history, not a row index.
use super::super::display_label;
use super::{Chat, CopyAction, Hit, Paint, chat_images};
use crate::attachment_desktop;
use bkpr_protocol::channels::*;
use bkpr_tui_framework::{Rect, Theme, tile};
use devicons::{File, FileIcon, icon_for_file};
use std::{path::Path, sync::LazyLock};

impl CopyAction {
    pub(in crate::app::chat) const fn button(self) -> tile::Action {
        let (name, icon) = match self {
            Self::Save => ("Save", "\u{f0193}"),
            Self::Download => ("Download", "\u{f01da}"),
        };
        tile::Action {
            name,
            icon,
            enabled: true,
        }
    }

    fn actions(self) -> &'static tile::Actions {
        static LOCAL: LazyLock<tile::Actions> =
            LazyLock::new(|| tile::Actions::new(CopyAction::Save.button(), Some(OPEN)));
        static REMOTE: LazyLock<tile::Actions> =
            LazyLock::new(|| tile::Actions::new(CopyAction::Download.button(), Some(OPEN)));
        match self {
            Self::Save => &LOCAL,
            Self::Download => &REMOTE,
        }
    }
}

const OPEN: tile::Action = tile::Action {
    name: "Open",
    icon: "\u{f03cc}",
    enabled: true,
};

pub(super) fn file_label(
    copy: CopyAction,
    attachment: &AttachmentDescriptor,
) -> tile::Content<'static> {
    let file = attachment.file.as_ref();
    let (name, mime) = file.map_or_else(
        || {
            (
                attachment
                    .alt_text
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("image.png"),
                "image/png",
            )
        },
        |file| (file.display_name.as_str(), file.mime_type.as_str()),
    );
    let icon = file_icon(name, mime);
    let lines = [
        display_label(name.as_bytes()),
        display_label(mime.as_bytes()),
        FileSize(attachment.byte_len).to_string(),
    ];
    tile::Content::new(lines, copy.actions(), icon)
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

fn file_icon(name: &str, mime: &str) -> tile::Icon {
    if let Some(icon) = catalog_icon(name) {
        let color = icon
            .color
            .strip_prefix('#')
            .filter(|hex| hex.len() == 6)
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .map(|rgb| {
                let [_, r, g, b] = rgb.to_be_bytes();
                [r, g, b]
            });
        return tile::Icon {
            glyph: icon.icon,
            color,
        };
    }
    tile::Icon {
        glyph: mime_icon(mime),
        color: None,
    }
}

fn catalog_icon(name: &str) -> Option<FileIcon> {
    fn lookup(key: &str) -> Option<FileIcon> {
        static MISS: LazyLock<FileIcon> = LazyLock::new(|| icon_for_file(File::new("/"), &None));
        // devicons 0.6.13 looks up the public name first. On a miss, the fixed
        // trailing slash short-circuits its directory check before any I/O.
        let mut file = File::new("/");
        file.name = key;
        let icon = icon_for_file(file, &None);
        (icon != *MISS).then_some(icon)
    }

    let basename = Path::new(name).file_name()?.to_str()?;
    lookup(basename).or_else(|| {
        let (_, ext) = basename.rsplit_once('.')?;
        if ext.is_empty() {
            return None;
        }
        lookup(ext).or_else(|| {
            if !ext.bytes().any(|byte| byte.is_ascii_uppercase()) {
                return None;
            }
            let mut lowercase = [0; MAX_ALT_TEXT_BYTES];
            let lowercase = lowercase.get_mut(..ext.len())?;
            lowercase.copy_from_slice(ext.as_bytes());
            lowercase.make_ascii_lowercase();
            lookup(std::str::from_utf8(lowercase).ok()?)
        })
    })
}

fn mime_icon(mime: &str) -> char {
    let essence = mime.split(';').next().unwrap_or(mime).trim();
    let family = essence.split_once('/').map_or("", |(family, _)| family);
    match essence {
        "application/pdf" => '\u{f0226}', // file-pdf-box
        "application/zip"
        | "application/gzip"
        | "application/x-tar"
        | "application/x-bzip2"
        | "application/x-xz"
        | "application/x-7z-compressed"
        | "application/vnd.rar"
        | "application/x-rar-compressed"
        | "application/zstd" => '\u{f06eb}', // folder-zip
        "text/markdown" | "text/x-markdown" => '\u{f0354}', // language-markdown
        "application/json" | "application/xml" | "text/html" => '\u{f022e}', // file-code
        _ if family.eq_ignore_ascii_case("image") => '\u{f021f}', // file-image
        _ if family.eq_ignore_ascii_case("audio") => '\u{f0223}', // file-music
        _ if family.eq_ignore_ascii_case("video") => '\u{f022b}', // file-video
        _ if family.eq_ignore_ascii_case("text") => '\u{f0219}', // file-document
        _ => '\u{f0214}',                 // file
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app::chat) struct CardKey {
    pub(in crate::app::chat) sequence: u64,
    pub(super) slot: usize,
}

pub(super) struct PaintedCard {
    key: CardKey,
    tile: tile::Card,
}

pub(super) const REFERENCE_ACTION: usize = 2;

#[derive(Default)]
pub(super) struct Cards {
    pub(super) visible: Vec<PaintedCard>,
    scaled: Vec<bkpr_tui_framework::ScaledGlyph>,
    targets: Vec<(CardKey, usize)>,
    pub(super) focus: Option<(CardKey, usize)>,
}

impl Cards {
    pub(super) fn clear(&mut self) {
        self.set_focus(None);
        self.clear_visible();
    }

    pub(super) fn clear_visible(&mut self) {
        self.scaled.clear();
        self.visible.clear();
        self.targets.clear();
    }

    pub(super) fn add_reference(&mut self, key: CardKey) {
        self.targets.push((key, REFERENCE_ACTION));
    }

    pub(super) fn discard_hidden_focus(&mut self) -> bool {
        if self
            .focus
            .is_some_and(|target| !self.targets.contains(&target))
        {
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
            .find(|c| c.tile.layout.outer().contains(x, y))
            .map(|c| c.key)
    }

    fn next(&self, forward: bool) -> Option<(CardKey, usize)> {
        let last = self.targets.len().checked_sub(1)?;
        let current = self
            .focus
            .and_then(|target| self.targets.iter().position(|&entry| entry == target));
        let next = match (forward, current) {
            (true, Some(index)) if index < last => index + 1,
            (false, Some(index)) if index > 0 => index - 1,
            (true, _) => 0,
            (false, _) => last,
        };
        Some(self.targets[next])
    }

    fn interaction(
        &self,
        key: CardKey,
        pointer: Option<(u16, u16)>,
        press: Option<(Rect, Hit)>,
    ) -> tile::Interaction {
        tile::Interaction {
            pointer,
            focused: self
                .focus
                .filter(|(target, index)| *target == key && *index != REFERENCE_ACTION)
                .map(|(_, i)| i),
            pressed: press.and_then(|(_, hit)| match hit {
                Hit::FileAction(target, i) if target == key => Some(i),
                _ => None,
            }),
        }
    }

    pub(super) fn chrome(
        &self,
        context: &mut tile::RenderContext<'_>,
        pointer: Option<(u16, u16)>,
        press: Option<(Rect, Hit)>,
    ) {
        for card in &self.visible {
            let interaction = self.interaction(card.key, pointer, press);
            context.paint(&card.tile, interaction);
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
    label: &tile::Content<'_>,
    key: CardKey,
    dim: tile::Dimensions,
    x: u16,
    y: i32,
    theme: &Theme,
    kitty_images: bool,
) {
    let area = paint.history;
    let Some(layout) = label.layout(dim, (x, y), area) else {
        return;
    };
    let interaction = paint
        .cards
        .interaction(key, paint.button_pointer, paint.button_press);
    paint.target(layout.outer(), Hit::File(key));
    let image_mounted = if kitty_images
        && file.may_have_thumbnail()
        && let Some(preview) = layout.preview(area)
    {
        if !wanted.contains(&file.id) {
            wanted.push(file.id.clone());
        }
        images
            .visible(channel, &file.id)
            .is_some_and(|image| preview.mount(&mut paint.images, image))
    } else {
        false
    };
    for index in 0..REFERENCE_ACTION {
        if let Some(rect) = layout.action(index) {
            paint.cards.targets.push((key, index));
            if interaction.revealed(layout) {
                paint.target(rect, Hit::FileAction(key, index));
            }
        }
    }
    paint.cards.visible.push(PaintedCard {
        key,
        tile: label.mount(
            &mut paint.surface.frame,
            layout,
            interaction,
            theme,
            image_mounted,
            &mut paint.cards.scaled,
        ),
    });
}

impl Chat {
    /// Optional physical glyphs for the last painted chat cell surface.
    pub(in crate::app) fn scaled_file_icons(&self) -> &[bkpr_tui_framework::ScaledGlyph] {
        &self.paint.cards.scaled
    }

    pub(in crate::app::chat) fn focus_card(&mut self, key: CardKey) {
        if let Some(card) = self.paint.cards.visible.iter().find(|c| c.key == key)
            && let Some(index) = card.tile.layout.navigate(None, true)
        {
            self.paint.cards.set_focus(Some((key, index)));
            self.redraw();
        }
    }

    pub(in crate::app::chat) fn focused_file_action(&self) -> Option<&'static str> {
        let (key, index) = self.paint.cards.focus?;
        if index == REFERENCE_ACTION {
            return self
                .paint
                .has_hit(Hit::FileReference(key))
                .then_some(OPEN.name);
        }
        let card = self.paint.cards.visible.iter().find(|c| c.key == key)?;
        card.tile.layout.action(index)?;
        Some(if index == 0 {
            self.copy_action.button().name
        } else {
            OPEN.name
        })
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
                if i == REFERENCE_ACTION {
                    self.open_file_reference(key)
                } else {
                    self.activate_file(key, i)
                }
            })
    }
    pub(super) fn activate_file(&mut self, key: CardKey, action: usize) -> super::super::Effect {
        if !self.paint.has_hit(Hit::FileAction(key, action)) {
            return super::super::Effect::None;
        }
        self.dispatch_file(key, action)
    }

    pub(super) fn open_file_reference(&mut self, key: CardKey) -> super::super::Effect {
        if !self.paint.has_hit(Hit::FileReference(key)) {
            return super::super::Effect::None;
        }
        self.dispatch_file(key, 1)
    }

    fn dispatch_file(&mut self, key: CardKey, action: usize) -> super::super::Effect {
        let Some(active) = &self.active else {
            return super::super::Effect::None;
        };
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
            self.paint.cards.clear_visible();
            self.paint.hits.clear();
        }

        fn draw(
            &mut self,
            key: CardKey,
            y: i32,
            file: &AttachmentDescriptor,
            label: &tile::Content<'_>,
        ) {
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
            let layout = self.paint.cards.visible[0].tile.layout;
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
    fn catalog_prefers_named_files_and_extensions_to_mime() {
        for (name, key) in [("tmux.conf", "tmux.conf"), ("notes.TXT", "txt")] {
            let expected = icon_for_file(Path::new(key), &None);
            let icon = file_icon(name, "audio/mpeg");
            let [r, g, b] = icon.color.expect("catalog match");
            assert_eq!(format!("#{r:02x}{g:02x}{b:02x}"), expected.color);
            assert_eq!(icon.glyph, expected.icon);
        }
    }

    #[test]
    fn catalog_does_not_consult_the_local_filesystem() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("report.PDF");
        std::fs::create_dir(&path).unwrap();
        let icon = file_icon(path.to_str().unwrap(), "application/octet-stream");
        assert_eq!(icon.glyph, '\u{eaeb}');
        assert_eq!(icon.color, Some([179, 11, 0]));
    }

    #[test]
    fn uncataloged_names_use_uncolored_mime_glyphs() {
        for (mime, glyph) in [
            ("image/png", '\u{f021f}'),
            ("application/pdf", '\u{f0226}'),
            ("application/octet-stream", '\u{f0214}'),
        ] {
            let icon = file_icon("payload.bkprdoc", mime);
            assert_eq!(icon.glyph, glyph, "{mime}");
            assert_eq!(icon.color, None, "{mime}");
        }
    }

    #[test]
    fn hover_replaces_only_the_two_detail_rows_without_moving_targets() {
        let mut fixture = Fixture::new(30);
        let top = 2;
        let file = attachment("résumé.pdf", "/private/temp/snapshot");
        let label = file_label(CopyAction::Save, &file);
        let area = fixture.paint.history;
        fixture.draw(KEY, top, &file, &label);
        let idle = fixture.paint.cards.visible[0].tile.layout;
        let expected = ["résumé.pdf", "application/pdf", "113 B"];
        assert_eq!(fixture.labels(), expected);
        let download = idle.action(0).unwrap();
        let open = idle.action(1).unwrap();
        assert!(!fixture.paint.has_hit(Hit::FileAction(KEY, 0)));

        fixture.reset_frame();
        fixture.paint.cards.set_focus(Some((KEY, REFERENCE_ACTION)));
        fixture.paint.button_pointer = Some((idle.outer().x, idle.outer().y));
        let next = top as u16 + tile::Dimensions::HEIGHT;
        use bkpr_tui_framework::text;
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
        let hover = fixture.paint.cards.visible[0].tile.layout;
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
        fixture.paint.button_pointer = Some((3, 4));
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
                &file_label(CopyAction::Save, &file),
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
        let area = fixture.paint.history;
        let png = fixture.paint.cards.visible[0].tile.layout;
        let jpeg = fixture.paint.cards.visible[1].tile.layout;
        assert!(png.preview(area).is_some());
        assert!(jpeg.preview(area).is_some());
        let open = png.action(1).unwrap();
        assert_eq!(fixture.paint.button_at((3, open.y)), None);
        assert_eq!(
            fixture.paint.button_at((open.x, open.y)),
            Some((open, Hit::FileAction(KEY, 1)))
        );
    }

    #[test]
    fn keyboard_traversal_preserves_card_identity_in_a_shared_row() {
        let mut fixture = Fixture::new(64);
        let mut file = attachment("README", "/private/snapshot");
        let metadata = file.file.as_mut().unwrap();
        metadata.mime_type = "application/octet-stream".into();
        metadata.download_only = true;
        let label = file_label(CopyAction::Save, &file);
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
