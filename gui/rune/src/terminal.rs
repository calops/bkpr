//! Projection of the canonical backend scene into Rune's terminal [`grid`](rune::grid).
//!
//! The backend's decoded frame stays the only terminal state: this module never parses
//! terminal output. Each visible row becomes one shared [`GridRow`]; a row is rebuilt only when
//! its canonical cells or the frame's default colors change, so Rune keeps the shaped layout of
//! every unchanged row across scene deltas.

use crate::fonts::CellMetrics;
use anyhow::Result;
use bkpr_mobile_core::terminal_images::{Draw, Textures, Toolkit, expand_gray};
use bkpr_protocol::{
    Cell, ColorSource, CursorShape, Frame, Image, ImageLayer, PixelFormat, Row,
    scene_wire::DecodedScene,
};
use rune::{
    Color, El, GridRow, Pixels, Span, SurfaceFit, TextDecoration, TextStyle, col, el, grid,
};
use std::{
    cell::{Cell as Slot, RefCell},
    rc::Rc,
};

/// The canonical scene of one pane and its projected rows.
///
/// Rows are shaped for one cell size; a display with another scale reshapes every row once.
pub struct TerminalScreen {
    revision: u64,
    frame: Option<Frame>,
    rows: RefCell<Vec<ProjectedRow>>,
    cell: Slot<CellMetrics>,
    theme: Slot<Option<Theme>>,
    textures: Textures<RunePixels>,
    images: Vec<(Pixels, Draw)>,
}

/// Keeps image generations as Rune pixels.
struct RunePixels;

impl Toolkit for RunePixels {
    type Texture = Pixels;

    fn copy(image: &Image) -> Pixels {
        Pixels::from_rgba(image.width, image.height, straight_rgba(image).collect())
    }

    fn holds(texture: &Pixels, image: &Image) -> bool {
        texture
            .with_rgba(|_, _, rgba| rgba.iter().copied().eq(straight_rgba(image)))
            .unwrap_or(false)
    }
}

fn straight_rgba(image: &Image) -> impl Iterator<Item = u8> + '_ {
    let format = image.format;
    image
        .pixels
        .chunks_exact(format.bytes_per_pixel())
        .flat_map(move |pixel| match format {
            PixelFormat::Rgb => [pixel[0], pixel[1], pixel[2], 255],
            PixelFormat::Rgba => [pixel[0], pixel[1], pixel[2], pixel[3]],
            PixelFormat::Gray | PixelFormat::GrayAlpha => expand_gray(pixel),
        })
}

/// The app theme's terminal colors: production resolves default and ANSI-16 cells per window,
/// while literal and extended colors keep their canonical RGB.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Theme {
    /// ANSI-16 palette.
    pub ansi: [[u8; 3]; 16],
    /// The well behind default-background cells.
    pub well: [u8; 3],
    /// The caret of an application that does not colour its own.
    pub ink: [u8; 3],
}

impl Theme {
    /// From packed sRGB values.
    pub fn new(ansi: [u32; 16], well: u32, ink: u32) -> Self {
        let unpack = |value: u32| [(value >> 16) as u8, (value >> 8) as u8, value as u8];
        Self {
            ansi: ansi.map(unpack),
            well: unpack(well),
            ink: unpack(ink),
        }
    }
}

impl Default for TerminalScreen {
    fn default() -> Self {
        Self {
            revision: 0,
            frame: None,
            rows: RefCell::default(),
            cell: Slot::new(CellMetrics::new(1.0)),
            theme: Slot::new(None),
            textures: Textures::default(),
            images: Vec::new(),
        }
    }
}

struct ProjectedRow {
    source: Row,
    grid: Rc<GridRow>,
    /// Backgrounds without their text, when images lie between the two.
    paper: Option<Rc<GridRow>>,
}

/// Default colors a row projection depends on besides its own cells.
#[derive(Clone, Copy, PartialEq)]
struct Defaults {
    foreground: [u8; 3],
    background: [u8; 3],
    cell: CellMetrics,
    theme: Option<Theme>,
}

impl Defaults {
    fn of(frame: &Frame, cell: CellMetrics, theme: Option<Theme>) -> Self {
        let (foreground, background) = match theme {
            Some(theme) => (theme.ansi[7], theme.well),
            None => (frame.foreground, frame.background),
        };
        Self {
            foreground,
            background,
            cell,
            theme,
        }
    }
}

impl TerminalScreen {
    /// A screen showing an already complete frame, for fixtures and headless renders.
    pub fn from_frame(revision: u64, frame: Frame) -> Self {
        let mut screen = Self {
            revision,
            frame: Some(frame),
            ..Self::default()
        };
        screen.place_images();
        screen.project(true);
        screen
    }

    /// Apply a full or delta scene. On error the previous frame stays presented unchanged.
    pub fn apply(&mut self, revision: u64, scene: DecodedScene) -> Result<()> {
        anyhow::ensure!(
            scene.revision == revision,
            "scene revision does not match its receipt"
        );
        self.textures.validate(&scene).map_err(anyhow::Error::msg)?;
        let (before, split) = (self.defaults(), self.splits());
        scene.apply(&mut self.revision, &mut self.frame)?;
        self.place_images();
        self.project(before != self.defaults() || split != self.splits());
        Ok(())
    }

    /// Copy the frame's new images and list its draws; the frame then keeps no pixels itself.
    fn place_images(&mut self) {
        self.images.clear();
        if let Some(frame) = &mut self.frame {
            let images = &mut self.images;
            self.textures
                .draw(frame, |_, pixels, draw| images.push((pixels.clone(), draw)));
            frame.images.clear();
        }
    }

    /// Whether images lie between the cell backgrounds and their text.
    fn splits(&self) -> bool {
        self.images
            .iter()
            .any(|(_, draw)| draw.layer == ImageLayer::BelowText)
    }

    /// The canonical revision last applied.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The canonical frame last applied.
    pub fn frame(&self) -> Option<&Frame> {
        self.frame.as_ref()
    }

    /// Plain text of each visible row, with concealed cells blank.
    pub fn text_rows(&self) -> Vec<String> {
        self.rows
            .borrow()
            .iter()
            .map(|row| row.grid.text().trim_end().to_owned())
            .collect()
    }

    fn defaults(&self) -> Option<Defaults> {
        self.frame
            .as_ref()
            .map(|frame| Defaults::of(frame, self.cell.get(), self.theme.get()))
    }

    /// Resolve default and ANSI-16 colors with the app theme; reshapes rows when it changes.
    pub fn set_theme(&self, theme: Theme) {
        if self.theme.replace(Some(theme)) != Some(theme) {
            self.project(true);
        }
    }

    fn project(&self, rebuild_all: bool) {
        let mut rows = self.rows.borrow_mut();
        let Some(frame) = &self.frame else {
            rows.clear();
            return;
        };
        let defaults = Defaults::of(frame, self.cell.get(), self.theme.get());
        let split = self.splits();
        rows.truncate(frame.rows.len());
        for (index, row) in frame.rows.iter().enumerate() {
            if !rebuild_all && rows.get(index).is_some_and(|held| held.source == *row) {
                continue;
            }
            let projected = ProjectedRow {
                source: row.clone(),
                grid: Rc::new(project_row(row, defaults, !split)),
                paper: split.then(|| Rc::new(paper_row(row, defaults))),
            };
            match rows.get_mut(index) {
                Some(held) => *held = projected,
                None => rows.push(projected),
            }
        }
    }

    /// Build the terminal element for `cell`, or `None` before the first frame.
    ///
    /// Everything is placed in canonical terminal pixels scaled to `cell`: images below the cell
    /// backgrounds, the backgrounds, images below the text, the text, images above it, and the
    /// caret.
    pub fn element(&self, cell: CellMetrics) -> Option<El> {
        let frame = self.frame.as_ref()?;
        if self.cell.replace(cell) != cell {
            self.project(true);
        }
        let defaults = Defaults::of(frame, cell, self.theme.get());
        let cells = |rows: Vec<Rc<GridRow>>| {
            grid(frame.size.cols, cell.width(), cell.height(), rows)
                .font(cell.style())
                .color(rgb(defaults.foreground))
        };
        let rows = self.rows.borrow();
        let mut text = cells(rows.iter().map(|row| row.grid.clone()).collect());
        if frame.cursor.visible {
            text = text.grid_caret(frame.cursor.x, frame.cursor.y);
        }
        let paper: Vec<_> = rows.iter().filter_map(|row| row.paper.clone()).collect();
        let paper = (!paper.is_empty()).then(|| cells(paper).a11y_hidden());
        let over = |child: El| child.pin(Some(0.0), Some(0.0), None, None);
        let layer = |wanted: ImageLayer| {
            self.images
                .iter()
                .filter(move |(_, draw)| draw.layer == wanted)
                .map(|(pixels, draw)| self.image(frame, cell, pixels, draw))
        };
        Some(
            col()
                .size(
                    cell.width() * f32::from(frame.size.cols),
                    cell.height() * f32::from(frame.size.rows),
                )
                .clip_rounded(0.0)
                .fill(rgb(defaults.background))
                .children(layer(ImageLayer::BelowBackground))
                .children(paper.map(over))
                .children(layer(ImageLayer::BelowText))
                .child(over(text).key("terminal-text"))
                .children(layer(ImageLayer::AboveText))
                .children(self.caret(frame, cell)),
        )
    }

    /// One draw: the whole image scaled so that its source rectangle fills the target, which
    /// clips the rest.
    fn image(&self, frame: &Frame, cell: CellMetrics, pixels: &Pixels, draw: &Draw) -> El {
        let unit_x = cell.width() / frame.size.cell_width.max(1) as f32;
        let unit_y = cell.height() / frame.size.cell_height.max(1) as f32;
        let scaled = |[x, y, width, height]: [i32; 4], x_scale: f32, y_scale: f32| {
            [
                x as f32 * x_scale,
                y as f32 * y_scale,
                width as f32 * x_scale,
                height as f32 * y_scale,
            ]
        };
        let [x, y, width, height] = scaled(draw.target, unit_x, unit_y);
        let zoom_x = width / draw.source[2].max(1) as f32;
        let zoom_y = height / draw.source[3].max(1) as f32;
        let [source_x, source_y, ..] = scaled(draw.source, zoom_x, zoom_y);
        let (full_width, full_height) = pixels.size();
        el().size(width, height)
            .clip_rounded(0.0)
            .pin(Some(x), Some(y), None, None)
            .a11y_hidden()
            .child(
                el().size(full_width as f32 * zoom_x, full_height as f32 * zoom_y)
                    .pin(Some(-source_x), Some(-source_y), None, None)
                    .pixels_fit(pixels, SurfaceFit::Stretch),
            )
    }

    /// The character under a block caret, in the well's color so that it stays readable.
    fn covered(&self, frame: &Frame, cell: CellMetrics) -> Option<El> {
        let cursor = &frame.cursor;
        let mut column = 0;
        let covered = frame
            .rows
            .get(usize::from(cursor.y))?
            .cells
            .iter()
            .find(|cell| {
                let start = column;
                column += u16::from(cell.width);
                (start..column).contains(&cursor.x)
            })?;
        if covered.style.invisible || covered.text.trim().is_empty() {
            return None;
        }
        let defaults = Defaults::of(frame, cell, self.theme.get());
        let mut shown = covered.clone();
        shown.style.inverse = false;
        shown.style.faint = false;
        shown.style.foreground = defaults.background;
        shown.style.foreground_source = ColorSource::Rgb(defaults.background);
        let columns = u16::from(shown.width);
        let row = Row { cells: vec![shown] };
        Some(
            grid(
                columns,
                cell.width(),
                cell.height(),
                vec![Rc::new(project_row(&row, defaults, false))],
            )
            .font(cell.style())
            .a11y_hidden()
            .pin(Some(0.0), Some(0.0), None, None),
        )
    }

    fn caret(&self, frame: &Frame, cell: CellMetrics) -> Option<El> {
        let cursor = &frame.cursor;
        if !cursor.visible {
            return None;
        }
        let ink = rgb(cursor
            .color
            .or_else(|| self.theme.get().map(|theme| theme.ink))
            .unwrap_or(frame.foreground));
        let (width, height) = (cell.width(), cell.height());
        let line = cell.pixel();
        let (left, top) = (f32::from(cursor.x) * width, f32::from(cursor.y) * height);
        let (top, mark) = match cursor.shape {
            CursorShape::Bar => (top, el().size(2.0 * line, height).fill(ink)),
            CursorShape::Underline => (
                top + height - 2.0 * line,
                el().size(width, 2.0 * line).fill(ink),
            ),
            CursorShape::Hollow => (top, el().size(width, height).border(line, ink)),
            CursorShape::Block => (
                top,
                el().size(width, height)
                    .fill(ink)
                    .children(self.covered(frame, cell)),
            ),
        };
        Some(
            mark.key("terminal-caret")
                .a11y_hidden()
                .pin(Some(left), Some(top), None, None),
        )
    }
}

/// Convert a canonical RGB triple.
pub fn rgb([r, g, b]: [u8; 3]) -> Color {
    Color::srgb(u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b))
}

fn resolve(
    source: ColorSource,
    literal: [u8; 3],
    default: [u8; 3],
    theme: Option<Theme>,
) -> [u8; 3] {
    match (theme, source) {
        (Some(_), ColorSource::Default) => default,
        (Some(theme), ColorSource::Palette(index @ 0..=15)) => theme.ansi[usize::from(index)],
        _ => literal,
    }
}

/// Resolved foreground and background of a cell after inverse and faint attributes.
fn cell_colors(cell: &Cell, defaults: Defaults) -> ([u8; 3], [u8; 3]) {
    let style = &cell.style;
    let foreground = resolve(
        style.foreground_source,
        style.foreground,
        defaults.foreground,
        defaults.theme,
    );
    let background = resolve(
        style.background_source,
        style.background,
        defaults.background,
        defaults.theme,
    );
    let (mut foreground, background) = if style.inverse {
        (background, foreground)
    } else {
        (foreground, background)
    };
    if style.faint {
        foreground = std::array::from_fn(|i| {
            ((u16::from(foreground[i]) + u16::from(background[i])) / 2) as u8
        });
    }
    (foreground, background)
}

/// Whether a narrow cell can be part of the row's shaped line without drifting off its column.
fn fits_line(text: &str) -> bool {
    let mut chars = text.chars();
    matches!((chars.next(), chars.next()), (Some(c), None) if c.is_ascii_graphic() || c == ' ')
}

#[derive(PartialEq)]
struct Attributes {
    foreground: [u8; 3],
    bold: bool,
    italic: bool,
    underline: Option<[u8; 3]>,
    strikethrough: bool,
    overline: bool,
}

impl Attributes {
    fn of(cell: &Cell, defaults: Defaults) -> Self {
        let style = &cell.style;
        let (foreground, _) = cell_colors(cell, defaults);
        let seen = !style.invisible;
        Self {
            foreground,
            bold: style.bold,
            italic: style.italic,
            underline: (seen && style.underline != 0).then(|| {
                resolve(
                    style.underline_source,
                    style.underline_color,
                    foreground,
                    defaults.theme,
                )
            }),
            strikethrough: seen && style.strikethrough,
            overline: seen && style.overline,
        }
    }

    fn decorations(&self, start: usize, end: usize) -> impl Iterator<Item = TextDecoration> {
        let underline = self
            .underline
            .map(|color| TextDecoration::underline(start..end).color(rgb(color)));
        let strike = self
            .strikethrough
            .then(|| TextDecoration::strikethrough(start..end));
        let overline = self.overline.then(|| TextDecoration::overline(start..end));
        underline.into_iter().chain(strike).chain(overline)
    }
}

/// Columns whose cells have a background of their own.
fn fills(row: &Row, defaults: Defaults) -> Vec<(u16, u16, [u8; 3])> {
    let mut fills: Vec<(u16, u16, [u8; 3])> = Vec::new();
    let mut column: u16 = 0;
    for cell in &row.cells {
        let end = column + u16::from(cell.width);
        let (_, background) = cell_colors(cell, defaults);
        if end > column && background != defaults.background {
            match fills.last_mut() {
                Some((_, last, color)) if *last == column && *color == background => *last = end,
                _ => fills.push((column, end, background)),
            }
        }
        column = end;
    }
    fills
}

fn filled(row: GridRow, fills: Vec<(u16, u16, [u8; 3])>) -> GridRow {
    fills.into_iter().fold(row, |row, (start, end, color)| {
        row.fill(start, end, rgb(color))
    })
}

/// Only the backgrounds of a row, for images that lie between them and the text.
fn paper_row(row: &Row, defaults: Defaults) -> GridRow {
    filled(
        GridRow::new("", Vec::new(), defaults.cell.style()),
        fills(row, defaults),
    )
}

fn project_row(row: &Row, defaults: Defaults, with_paper: bool) -> GridRow {
    let mut line = String::with_capacity(row.cells.len());
    let mut runs: Vec<(usize, usize, Attributes)> = Vec::new();
    let mut pinned = Vec::new();
    let mut column: u16 = 0;
    for cell in &row.cells {
        if cell.width == 0 {
            continue;
        }
        let width = u16::from(cell.width);
        let attributes = Attributes::of(cell, defaults);
        let visible = !cell.style.invisible && !cell.text.is_empty();
        let start = line.len();
        if visible && width == 1 && fits_line(&cell.text) {
            line.push_str(&cell.text);
        } else {
            line.extend(std::iter::repeat_n(' ', usize::from(width)));
            if visible {
                pinned.push((column, width, cell.text.to_string(), attributes));
                column += width;
                continue;
            }
        }
        let end = line.len();
        match runs.last_mut() {
            Some((_, run_end, run)) if *run_end == start && *run == attributes => *run_end = end,
            _ => runs.push((start, end, attributes)),
        }
        column += width;
    }
    let mut spans = Vec::new();
    let mut decorations = Vec::new();
    for (start, end, attributes) in &runs {
        let plain =
            attributes.foreground == defaults.foreground && !attributes.bold && !attributes.italic;
        if !plain {
            let mut span = Span::new(*start, *end).color(rgb(attributes.foreground));
            if attributes.bold {
                span = span.bold();
            }
            if attributes.italic {
                span = span.italic();
            }
            spans.push(span);
        }
        decorations.extend(attributes.decorations(*start, *end));
    }
    let mut projected =
        GridRow::new(line, spans, defaults.cell.style()).text_decorations(decorations);
    if with_paper {
        projected = filled(projected, fills(row, defaults));
    }
    for (column, width, text, attributes) in pinned {
        let weight = if attributes.bold { 700.0 } else { 400.0 };
        let mut style = TextStyle {
            weight,
            ..defaults.cell.style()
        };
        if attributes.italic {
            style = style.italic();
        }
        let end = text.len();
        projected = projected.cell(column, width, text, style, rgb(attributes.foreground));
        for decoration in attributes.decorations(0, end) {
            projected = projected.cell_decoration(column, decoration);
        }
    }
    projected
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures;
    use bkpr_protocol::scene_wire;

    #[test]
    fn projects_text_styles_and_backgrounds_from_canonical_cells() {
        let screen = TerminalScreen::from_frame(7, fixtures::terminal_frame());
        let rows = screen.text_rows();
        assert_eq!(rows[0], "$ cargo test -p bkpr-mobile-rune");
        assert!(rows.iter().any(|row| row.contains("test result: ok")));
        let rows = screen.rows.borrow();
        let status = &rows[2].grid;
        assert!(
            status.fill_count() > 0,
            "inverse status bar draws its background"
        );
        assert!(!status.spans().is_empty(), "colored cells become spans");
    }

    #[test]
    fn keeps_shaped_rows_that_a_delta_did_not_change() {
        let mut screen = TerminalScreen::from_frame(1, fixtures::terminal_frame());
        let shaped = |screen: &TerminalScreen| -> Vec<Rc<GridRow>> {
            screen
                .rows
                .borrow()
                .iter()
                .map(|row| row.grid.clone())
                .collect()
        };
        let before = shaped(&screen);
        let full = scene_wire::encode(&fixtures::terminal_frame(), 2, None, 2, &[]).unwrap();
        let baseline = (1, std::sync::Arc::new(fixtures::terminal_frame()));
        let mut changed = fixtures::terminal_frame();
        changed.rows[1] = fixtures::text_row("changed", changed.size.cols);
        let delta = scene_wire::encode(&changed, 2, Some(&baseline), 1, &[]).unwrap();
        let delta = scene_wire::decode(&delta).unwrap();
        assert_eq!(delta.base_revision, Some(1), "encoder produced a row delta");
        screen.apply(2, delta).unwrap();
        let after = shaped(&screen);
        assert!(
            Rc::ptr_eq(&before[0], &after[0]),
            "unchanged row keeps its shaping"
        );
        assert!(!Rc::ptr_eq(&before[1], &after[1]), "changed row is rebuilt");
        assert_eq!(screen.text_rows()[1], "changed");
        assert_eq!(screen.revision(), 2);
        let stale = scene_wire::decode(&full).unwrap();
        assert!(
            screen.apply(3, stale).is_err(),
            "a mismatched receipt is refused"
        );
        assert_eq!(
            screen.text_rows()[1],
            "changed",
            "a refused scene leaves the frame"
        );
    }

    #[test]
    fn wide_and_non_ascii_cells_are_pinned_to_their_columns() {
        let mut row = fixtures::text_row("ab", 6);
        row.cells[2] = fixtures::cell("界", 2);
        row.cells[3] = fixtures::cell("", 0);
        row.cells[4] = fixtures::cell("é", 1);
        let projected = project_row(
            &row,
            Defaults {
                foreground: fixtures::FOREGROUND,
                background: fixtures::BACKGROUND,
                cell: CellMetrics::new(1.0),
                theme: None,
            },
            true,
        );
        assert_eq!(projected.text(), "ab    ");
        assert_eq!(projected.cell_count(), 2);
    }

    /// A frame drawing the top right pixel of a 2×2 image over cell (1, 0), below the text.
    fn frame_with_image() -> Frame {
        let mut frame = fixtures::terminal_frame();
        frame.images = vec![std::sync::Arc::new(Image {
            id: 1,
            generation: 1,
            width: 2,
            height: 2,
            format: PixelFormat::GrayAlpha,
            pixels: vec![10, 255, 20, 128, 30, 255, 40, 255],
            source: None,
        })];
        frame.placements = vec![bkpr_protocol::Placement {
            image_id: 1,
            generation: 1,
            placement_id: 0,
            col: 1,
            row: 0,
            offset_x: 0,
            offset_y: 0,
            width: frame.size.cell_width,
            height: frame.size.cell_height,
            source_x: 1,
            source_y: 0,
            source_width: 1,
            source_height: 1,
            layer: ImageLayer::BelowText,
            z: 0,
        }];
        frame
    }

    #[test]
    fn images_are_copied_once_and_split_text_from_its_background() {
        let frame = frame_with_image();
        let full = scene_wire::decode(&scene_wire::encode(&frame, 1, None, 0, &[]).unwrap());
        let mut screen = TerminalScreen::default();
        screen.apply(1, full.unwrap()).unwrap();
        let pixels = screen.images[0].0.clone();
        assert_eq!(
            pixels.to_rgba().unwrap().2,
            [
                10, 10, 10, 255, 20, 20, 20, 128, 30, 30, 30, 255, 40, 40, 40, 255
            ]
        );
        assert!(screen.frame().unwrap().images.is_empty());
        {
            let rows = screen.rows.borrow();
            assert_eq!(rows[2].grid.fill_count(), 0);
            assert!(rows[2].paper.as_ref().unwrap().fill_count() > 0);
        }

        // A later scene names the image without sending it again.
        let mut moved = frame.clone();
        moved.placements[0].col = 3;
        moved.placements[0].layer = ImageLayer::AboveText;
        let held = frame.image_keys();
        let baseline = (1, std::sync::Arc::new(frame.clone()));
        let delta = scene_wire::encode(&moved, 2, Some(&baseline), 1, &held).unwrap();
        screen
            .apply(2, scene_wire::decode(&delta).unwrap())
            .unwrap();
        let reused = screen.images[0].0.signature() == pixels.signature();
        assert!(reused, "the copy is reused");
        assert!(screen.rows.borrow()[2].paper.is_none());
        assert!(screen.rows.borrow()[2].grid.fill_count() > 0);

        // An image nobody has is refused without touching the shown scene.
        moved.placements[0].generation = 9;
        moved.images.clear();
        let unknown = scene_wire::encode(&moved, 3, None, 0, &[]).unwrap();
        assert!(
            screen
                .apply(3, scene_wire::decode(&unknown).unwrap())
                .is_err()
        );
        assert_eq!(screen.revision(), 2);
        assert_eq!(screen.images.len(), 1);
    }
}
