use palette::color_difference::Wcag21RelativeContrast;

/// A half-open rectangle in terminal cell coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    /// Leftmost column.
    pub x: u16,
    /// Topmost row.
    pub y: u16,
    /// Number of columns; zero makes the rectangle empty.
    pub width: u16,
    /// Number of rows; zero makes the rectangle empty.
    pub height: u16,
}
impl Rect {
    /// Whether the point lies within the rectangle's saturating half-open bounds.
    pub fn contains(self, x: u16, y: u16) -> bool {
        x >= self.x
            && y >= self.y
            && x < self.x.saturating_add(self.width)
            && y < self.y.saturating_add(self.height)
    }
    /// Inset both horizontal edges, keeping at least one column if nonempty.
    pub fn inset_horizontal(self, columns: u16) -> Self {
        let columns = columns.min(self.width.saturating_sub(1) / 2);
        Self {
            x: self.x.saturating_add(columns),
            width: self.width - 2 * columns,
            ..self
        }
    }
    /// Return this extent with at least one cell per axis and `screen`'s pixel metrics.
    pub fn size(self, screen: Size) -> Size {
        Size {
            cols: self.width.max(1),
            rows: self.height.max(1),
            ..screen
        }
    }
}

/// A trusted, single-glyph candidate for two- or three-times text size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScaledGlyph {
    x: u16,
    y: u16,
    glyph: char,
    width: u16,
    scale: u16,
}

impl ScaledGlyph {
    const MIN_SCALE: u16 = 2;
    const MAX_SCALE: u16 = 3;

    /// Measure a printable scalar for double-size text at source-local `(x, y)`.
    /// Rejects invalid or zero-width glyphs and positions whose extent overflows.
    pub fn new(x: u16, y: u16, glyph: char) -> Option<Self> {
        use unicode_width::UnicodeWidthChar;

        // A Nerd Font scalar is printable in the host symbol font even though
        // Rust's Unicode debug escaping treats private use as unprintable.
        let private_use = matches!(
            glyph,
            '\u{e000}'..='\u{f8ff}' | '\u{f0000}'..='\u{ffffd}' | '\u{100000}'..='\u{10fffd}'
        );
        if is_scene_protocol_char(glyph)
            || glyph.is_whitespace()
            || (!private_use && !glyph.is_ascii_graphic() && glyph.escape_debug().next() != Some(glyph))
        {
            return None;
        }
        let width = match glyph.width()? {
            1 => 1,
            2 => 2,
            _ => return None,
        };
        Self { x, y, glyph, width, scale: Self::MIN_SCALE }.at_scale(x, y, Self::MIN_SCALE)
    }

    /// Set a new source-local anchor and scale (2 or 3) without remeasuring the
    /// glyph. Returns `None` if the factor is unsupported or the extent overflows.
    pub fn at_scale(self, x: u16, y: u16, scale: u16) -> Option<Self> {
        if !(Self::MIN_SCALE..=Self::MAX_SCALE).contains(&scale) {
            return None;
        }
        x.checked_add(scale * self.width)?;
        y.checked_add(scale)?;
        Some(Self { x, y, scale, ..self })
    }

    /// The ordinary scalar to place at the source-local fallback anchor.
    pub fn glyph(self) -> char {
        self.glyph
    }

    /// The ordinary glyph's measured width at native size, in cells.
    pub fn native_width(self) -> u16 {
        self.width
    }

    /// The full source-local block at the requested scale.
    pub fn bounds(self) -> Rect {
        Rect {
            x: self.x,
            y: self.y,
            width: self.width * self.scale,
            height: self.scale,
        }
    }

    fn position(self) -> (u16, u16) {
        (self.y, self.x)
    }

    fn columns(self) -> (u16, u16) {
        (self.x, self.x + self.scale * self.width)
    }

    fn rows(self) -> std::ops::Range<u16> {
        self.y..self.y + self.scale
    }
}

fn intersection(a: Rect, b: Rect) -> Option<Rect> {
    let (x, y) = (a.x.max(b.x), a.y.max(b.y));
    let right = (a.x + a.width).min(b.x + b.width);
    let bottom = (a.y + a.height).min(b.y + b.height);
    (x < right && y < bottom).then(|| Rect { x, y, width: right - x, height: bottom - y })
}

fn intersects(a: Rect, b: Rect) -> bool {
    intersection(a, b).is_some()
}

#[path = "popup_perimeter.rs"]
mod popup_perimeter;
#[path = "live_pixel_admission.rs"]
mod live_pixel_admission;
pub(crate) use live_pixel_admission::PixelBudget;

/// Cell opacity and image participation for a surface.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SurfaceContent<'a> {
    /// Opaque cells and image placements from the frame.
    #[default]
    All,
    /// Opaque live pixels. Composition may retain the last complete submission
    /// while the current fit is being retiled within the shared graphics budget.
    LivePixels(crate::pixel_view::Live<'a>),
    /// Opaque popup with a rounded outline. When the composed backgrounds around its
    /// exposed edges distinguish its fill, omit the outline and show the surfaces
    /// below through the top and bottom rows.
    AdaptivePopup {
        /// Explicit popup background; unknown colors retain the outline.
        fill: ColorSource,
        /// Screen cells intentionally joined to the popup, excluded from comparison.
        attachment: Option<Rect>,
    },
    /// Opaque cells only, covering the entire surface rectangle.
    Cells,
    /// Opaque cells inside a source-local, half-open clip. The surface origin
    /// is unchanged; cells outside its frame or viewport are never projected.
    /// Partial wide glyphs become blank cells rather than split glyphs.
    CellsClipped(
        /// Source-local cell bounds to project.
        Rect,
    ),
    /// Source-local cells with the same bounds as `CellsClipped`, retaining
    /// earlier intersecting graphics below text instead of removing them.
    /// Later opaque surfaces still occlude both these cells and their underlay.
    CellsWithUnderlay(
        /// Source-local cell bounds whose earlier images remain below text.
        Rect,
    ),
    /// Source-local clipped cells that annotate content without owning input or
    /// the cursor. Images are ignored; the annotation never hides a logical
    /// cursor beneath it and cannot acquire focus, even when `focused` is true.
    /// Default foreground/background inherit the visible colors already composed
    /// beneath each cell; explicit colors remain caller-owned.
    /// With confirmed RGB, default ink on blank underlays may use the higher
    /// contrast of the caller's normal frame foreground/background colors.
    Annotation(
        /// Source-local cell bounds to paint without contributing hit geometry.
        Rect,
    ),
    /// Image placements only; cells, cursor ownership and hit testing are ignored.
    Graphics,
    /// Optional image placements whose loss may trigger a caller fallback
    /// before displacing live pixel views or exceeding the composed resource
    /// limit. Cells, cursor ownership and hit testing are ignored like `Graphics`.
    OptionalGraphics,
}
/// View-local default and indexed colors, leaving explicit RGB colors unchanged.
/// Missing palette entries fall back to the canonical frame palette. Defaults equal
/// to the host's observed defaults keep its native encoding.
#[derive(Clone, Copy, Debug)]
pub struct PaletteOverride<'a> {
    /// Replacement default foreground, or `None` to retain the frame color.
    pub foreground: Option<[u8; 3]>,
    /// Replacement default background, or `None` to retain the frame color.
    pub background: Option<[u8; 3]>,
    /// Indexed colors, starting at palette entry zero.
    pub palette: &'a [[u8; 3]],
    /// First sixteen entries to retain from the frame rather than replace.
    pub preserve_ansi: u16,
}
impl PaletteOverride<'_> {
    fn entry<'a>(&'a self, frame: &'a Frame, index: usize) -> Option<&'a [u8; 3]> {
        if index >= 16 || self.preserve_ansi & (1 << index) == 0 {
            self.palette.get(index).or_else(|| frame.palette.get(index))
        } else {
            frame.palette.get(index)
        }
    }
}
/// A borrowed frame projected at a scene-local origin without modifying canonical data.
pub struct Surface<'a> {
    /// Stable hit-test identity and image-resource scope within the renderer.
    pub id: &'a str,
    /// Destination cell bounds, which must fit entirely within the scene.
    pub rect: Rect,
    /// Canonical cells, cursor, colors and generation-qualified image resources.
    pub frame: &'a Frame,
    /// Presentation colors for defaults and indexed colors, never explicit RGB.
    pub palette: Option<PaletteOverride<'a>>,
    /// Which cells and images participate in composition.
    pub content: SurfaceContent<'a>,
    /// Source-local selection spans, sorted by row with at most one span per row.
    pub selection: &'a [SelectionSpan],
    /// Source-local search spans sorted by row/start; selection takes precedence.
    pub search: &'a [SearchSpan],
    /// Whether this surface owns the logical cursor; choose at most one per scene.
    pub focused: bool,
    /// Client-selected presentation only; canonical styles and image resources stay unchanged.
    pub faint: bool,
}
impl<'a> Surface<'a> {
    /// Paint the horizontal space around this surface using its effective
    /// background. `body` must be the rectangle before a symmetric horizontal
    /// inset was applied, and `blank` must be a rowless frame.
    pub fn horizontal_gutters(&self, body: Rect, blank: &'a Frame) -> Option<[Surface<'a>; 2]> {
        let width = self.rect.x.saturating_sub(body.x);
        (width != 0).then(|| {
            let background = self.palette.and_then(|palette| palette.background)
                .unwrap_or(self.frame.background);
            [body.x, self.rect.x + self.rect.width].map(|x| Surface {
                id: "ui:horizontal-gutter",
                rect: Rect { x, width, ..self.rect },
                frame: blank,
                palette: Some(PaletteOverride {
                    foreground: None,
                    background: Some(background),
                    palette: &[],
                    preserve_ansi: 0,
                }),
                content: SurfaceContent::Cells,
                selection: &[],
                search: &[],
                focused: false,
                faint: self.faint,
            })
        })
    }

    fn cell_rect(&self) -> Option<Rect> {
        match self.content {
            SurfaceContent::Graphics | SurfaceContent::OptionalGraphics => None,
            SurfaceContent::All
            | SurfaceContent::LivePixels(_)
            | SurfaceContent::AdaptivePopup { .. }
            | SurfaceContent::Cells => Some(self.rect),
            SurfaceContent::CellsClipped(clip)
            | SurfaceContent::CellsWithUnderlay(clip)
            | SurfaceContent::Annotation(clip) => {
                let width = self.rect.width.min(self.frame.size.cols);
                let height = self.rect.height.min(self.frame.size.rows);
                let left = clip.x.min(width);
                let top = clip.y.min(height);
                let right = clip.x.saturating_add(clip.width).min(width);
                let bottom = clip.y.saturating_add(clip.height).min(height);
                (left < right && top < bottom).then(|| Rect {
                    x: self.rect.x.saturating_add(left),
                    y: self.rect.y.saturating_add(top),
                    width: right - left,
                    height: bottom - top,
                })
            }
        }
    }

    fn interactive(&self) -> bool {
        !matches!(
            self.content,
            SurfaceContent::Graphics
                | SurfaceContent::OptionalGraphics
                | SurfaceContent::Annotation(_)
        )
    }

    fn interaction_rect(&self) -> Option<Rect> {
        self.interactive().then(|| self.cell_rect()).flatten()
    }
}

/// Optional cell-aligned artwork backed by glyphs on a scene surface.
///
/// Groups replace their fallback cells only when the entire group is visible
/// and fits after ordinary scene graphics. The caller keeps the fallback text.
pub struct CellArtwork {
    text: &'static str,
    before: &'static str,
    pub(crate) frame: Frame,
    pub(crate) groups: Vec<(Rect, std::ops::Range<usize>)>,
}

impl CellArtwork {
    /// Attach to the named full-viewport text surface and stack below the
    /// named later surface. Both IDs must be present for artwork to appear.
    pub fn new(size: Size, text: &'static str, before: &'static str) -> Self {
        Self {
            text,
            before,
            frame: graphics_frame(size),
            groups: Vec::new(),
        }
    }

    /// Clear the previous presentation, retaining storage for the next frame.
    pub fn reset(&mut self, size: Size) {
        self.frame.size = size;
        self.frame.images.clear();
        self.frame.placements.clear();
        self.groups.clear();
    }

    pub(crate) fn room_for(&self, count: usize) -> bool {
        self.frame.placements.len() + count <= geometry::MAX_PLACEMENTS
    }
}
/// Back-to-front layers composed into one physical terminal update.
pub struct Scene<'a> {
    /// Physical viewport dimensions and cell pixel metrics.
    pub size: Size,
    /// Layers in paint order; later opaque cells cover earlier cells and images.
    pub surfaces: Vec<Surface<'a>>,
}
impl Scene<'_> {
    /// Return the topmost interactive cell surface; graphics and annotations pass through.
    pub fn hit_test(&self, x: u16, y: u16) -> Option<&str> {
        self.surfaces
            .iter()
            .rev()
            .find(|s| s.interaction_rect().is_some_and(|rect| rect.contains(x, y)))
            .filter(|s| !matches!(s.content, SurfaceContent::LivePixels(_)))
            .map(|s| s.id)
    }
    /// Capture cell geometry without submitting it. Live pixels are blocked
    /// until [`Renderer::hit_map`] confirms their admission.
    pub fn hit_map(&self) -> HitMap {
        self.capture_hits(|_| false, |_| false)
    }

    /// Cells of one surface that no later layer covers, optionally as if `without`
    /// were absent.
    fn uncovered(&self, index: usize, area: Rect, without: Option<usize>) -> Vec<Rect> {
        let mut visible: Vec<_> = self.surfaces[index]
            .cell_rect()
            .and_then(|rect| intersection(rect, area))
            .into_iter()
            .collect();
        for (upper_index, upper) in self.surfaces.iter().enumerate().skip(index + 1) {
            if matches!(upper.content, SurfaceContent::Annotation(_)) || without == Some(upper_index) {
                continue;
            }
            let Some(cover) = upper.cell_rect() else {
                continue;
            };
            visible = visible
                .into_iter()
                .flat_map(|rect| subtract(rect, cover))
                .collect();
        }
        visible
    }

    fn capture_hits(
        &self,
        pixel_presented: impl Fn(usize) -> bool,
        reduced: impl Fn(usize) -> bool,
    ) -> HitMap {
        HitMap {
            regions: self
                .surfaces
                .iter()
                .enumerate()
                .filter_map(|(index, s)| {
                    let reduced = reduced(index);
                    s.cell_rect().map(|rect| HitRegion {
                        id: s.id.to_owned(),
                        rect: if reduced { popup_perimeter::kept(rect) } else { rect },
                        reduced,
                        interactive: s.interactive(),
                        blocked: matches!(s.content, SurfaceContent::LivePixels(_))
                            && !pixel_presented(index),
                    })
                })
                .collect(),
        }
    }
}
/// Owned event geometry from the exact scene submitted to the renderer.
pub struct HitMap {
    regions: Vec<HitRegion>,
}
struct HitRegion {
    id: String,
    rect: Rect,
    /// An adaptive popup that gave its outline rows back.
    reduced: bool,
    interactive: bool,
    blocked: bool,
}
impl HitMap {
    /// The remaining cells of an adaptive popup that gave its outline rows back.
    pub(crate) fn reduced(&self, id: &str) -> Option<Rect> {
        self.regions
            .iter()
            .find(|region| region.reduced && region.id == id)
            .map(|region| region.rect)
    }

    /// Return the topmost captured interactive cell surface at the point.
    pub fn hit_test(&self, x: u16, y: u16) -> Option<&str> {
        self.hit_test_through_blocked(x, y, &[])
    }

    /// Hit test while letting the caller's named, unsubmitted pixel surfaces pass through.
    /// Admitted pixel surfaces and other blockers still stop the search.
    pub fn hit_test_through_blocked(&self, x: u16, y: u16, pass: &[&str]) -> Option<&str> {
        self.regions
            .iter()
            .rev()
            .find(|region| {
                (region.interactive || region.blocked)
                    && region.rect.contains(x, y)
                    && !(region.blocked && pass.contains(&region.id.as_str()))
            })
            .filter(|region| !region.blocked)
            .map(|region| region.id.as_str())
    }

    /// Return the topmost cell layer that covers earlier content, including
    /// passive annotations. Graphics-only surfaces do not mask this lookup.
    pub fn cell_cover(&self, x: u16, y: u16) -> Option<(&str, Rect)> {
        self.regions
            .iter()
            .rev()
            .find(|region| region.rect.contains(x, y))
            .filter(|region| !region.blocked)
            .map(|region| (region.id.as_str(), region.rect))
    }
}
/// An unadorned terminal-default style with fallback RGB values.
pub fn default_style() -> Style {
    Style {
        foreground: [220, 220, 220],
        background: [24, 24, 24],
        underline_color: [220, 220, 220],
        foreground_source: ColorSource::Default,
        background_source: ColorSource::Default,
        underline_source: ColorSource::Default,
        bold: false,
        italic: false,
        faint: false,
        blink: false,
        inverse: false,
        invisible: false,
        strikethrough: false,
        overline: false,
        underline: 0,
    }
}
/// Allocate a space-filled cell frame with a hidden cursor and no image resources.
pub fn blank(size: Size) -> Frame {
    let mut frame = graphics_frame(size);
    let style = default_style();
    frame.rows = (0..size.rows)
        .map(|_| Row {
            cells: (0..size.cols)
                .map(|_| Cell {
                    text: " ".into(),
                    width: 1,
                    style: style.clone(),
                    hyperlink: None,
                })
                .collect(),
        })
        .collect();
    frame
}

/// Create frame metadata with no rows or image resources and a hidden cursor.
pub fn graphics_frame(size: Size) -> Frame {
    let style = default_style();
    Frame {
        size,
        rows: Vec::new(),
        cursor: Cursor {
            x: 0,
            y: 0,
            visible: false,
            blinking: false,
            shape: CursorShape::Block,
            color: None,
        },
        foreground: style.foreground,
        background: style.background,
        palette: vec![
            [0, 0, 0],
            [205, 49, 49],
            [13, 188, 121],
            [229, 229, 16],
            [36, 114, 200],
            [188, 63, 188],
            [17, 168, 205],
            [229, 229, 229],
            [102, 102, 102],
            [241, 76, 76],
            [35, 209, 139],
            [245, 245, 67],
            [59, 142, 234],
            [214, 112, 214],
            [41, 184, 219],
            [255, 255, 255],
        ],
        images: Vec::new(),
        placements: Vec::new(),
        alternate_screen: false,
        mouse_reporting: false,
        scrollback_total: 0,
        scrollback_offset: 0,
    }
}
/// Write sanitized UI text using whole extended-grapheme cell geometry.
///
/// Leading zero-width graphemes are omitted; later zero-width text attaches only
/// to a glyph written by this call. Stops before a whole grapheme would cross the
/// row's right edge. Any existing glyph intersected by the write is erased in
/// full; `selected` inverts the written cells, not the erased boundary cells.
///
/// Canonical cells support glyph widths up to two. Wider graphemes use scalar
/// cells only when their widths sum to the same extent and each scalar fits
/// that contract; otherwise a replacement glyph and spaces preserve the
/// measured extent. The source string and canonical native pane frames are
/// never modified.
pub fn text(frame: &mut Frame, x: u16, y: u16, value: &str, selected: bool) {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthChar;

    let Some(row) = frame.rows.get_mut(y as usize) else {
        return;
    };
    let value = if value.chars().any(is_scene_protocol_char) {
        std::borrow::Cow::Owned(safe_text(value))
    } else {
        std::borrow::Cow::Borrowed(value)
    };
    let mut style = default_style();
    style.foreground = frame.foreground;
    style.background = frame.background;
    let mut column = usize::from(x);
    let mut lead = None;
    for grapheme in value.graphemes(true) {
        let width = unicode_width::UnicodeWidthStr::width(grapheme);
        if column + width > row.cells.len() {
            break;
        }
        if let Ok(width @ 0..=2) = u8::try_from(width) {
            write_ui_glyph(&mut row.cells, &mut column, &mut lead, grapheme, width, &style, selected);
        } else if grapheme
            .chars()
            .all(|ch| UnicodeWidthChar::width(ch).unwrap_or(0) <= 2)
            && grapheme
                .chars()
                .map(|ch| UnicodeWidthChar::width(ch).unwrap_or(0))
                .sum::<usize>()
                == width
        {
            for ch in grapheme.chars() {
                let width = u8::try_from(UnicodeWidthChar::width(ch).unwrap_or(0))
                    .expect("scalar width is at most two");
                let mut encoded = [0; 4];
                write_ui_glyph(&mut row.cells, &mut column, &mut lead, ch.encode_utf8(&mut encoded), width, &style, selected);
            }
        } else {
            write_ui_glyph(&mut row.cells, &mut column, &mut lead, "\u{fffd}", 1, &style, selected);
            for _ in 1..width {
                write_ui_glyph(&mut row.cells, &mut column, &mut lead, " ", 1, &style, selected);
            }
        }
    }
}

fn write_ui_glyph(
    cells: &mut [Cell],
    column: &mut usize,
    lead: &mut Option<usize>,
    value: &str,
    width: u8,
    style: &Style,
    selected: bool,
) {
    if width == 0 {
        if let Some(lead) = *lead {
            cells[lead].text.push_str(value);
        }
        return;
    }
    let start = *column;
    let end = start + usize::from(width);
    erase_glyph_boundaries(cells, start, end, style);
    for (offset, cell) in cells[start..end].iter_mut().enumerate() {
        cell.text.clear();
        if offset == 0 {
            cell.text.push_str(value);
        }
        cell.width = if offset == 0 { width } else { 0 };
        cell.style.clone_from(style);
        cell.style.inverse = selected;
        cell.hyperlink = None;
    }
    *lead = Some(start);
    *column = end;
}

impl TerminalGuard {
    /// Enter raw alternate-screen mode and request input, color and capability reports.
    ///
    /// Dropping the guard restores terminal modes. Returns an error if setup or output fails.
    pub fn enter() -> Result<Self> {
        use std::io::IsTerminal;

        crossterm::terminal::enable_raw_mode()?;
        let seed = uuid::Uuid::new_v4().as_u128();
        let mut guard = Self {
            graphics: GraphicsState::new((seed as u32 & 0x3ffff800) | 0x80000000),
            kitty_keyboard: false,
            clipboard_mode: None,
            requested_clipboard_mode: None,
            theme_mode: None,
            background: background::Background::default(),
            notification_probe: crate::notification::Probe::default(),
            notifications: VecDeque::new(),
            observed_focus: None,
            drop_device: crate::dnd::Device::default(),
            scaled_text: scaled_text::Probe::default(),
            fence: None,
        };
        let mut out = std::io::stdout();
        out.write_all(b"\x1b[?1049h\x1b[?2004h")?;
        if out.is_terminal()
            && std::io::stdin().is_terminal()
            && let Ok(size) = crossterm::terminal::window_size()
        {
            guard.scaled_text = scaled_text::Probe::begin(
                &mut out,
                size.columns,
                size.rows,
                (seed >> 96) as u32,
                Instant::now(),
            )?;
        }
        out.write_all(b"\x1b[?1004h\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h\x1bP+q5463\x1b\\\x1bP+q524742\x1b\\\x1b[?u\x1b[?5522$p\x1b[?2031$p")?;
        guard.prepare_background_query();
        out.write_all(&ColorProbe::query())?;
        guard.notification_probe.begin(&mut out, Instant::now())?;
        out.flush()?;
        guard.drop_device.probe(&mut out)?;
        Ok(guard)
    }
}
/// Subtract an opaque surface from physical image projections. Only newly
/// clipped/rescaled visible fragments allocate raster bytes, with the original
/// sampler phase retained even across several overlapping UI layers.
fn occlude(placements: &mut Vec<geometry::Projection>, cover: Rect, size: Size) -> Result<()> {
    clip_projections(placements, cover, size, false)
}

/// Retain the existing sampler and resources when moving covered material below
/// text. Both opaque clipping and text underlays use this one fragment path.
fn clip_projections(
    placements: &mut Vec<geometry::Projection>,
    cover: Rect,
    size: Size,
    underlay: bool,
) -> Result<()> {
    let cover = pixel_bounds(cover, size);
    let mut output = Vec::with_capacity(placements.len());
    for p in placements.drain(..) {
        clip_projection(p, cover, size, underlay, |fragment| output.push(fragment));
        if output.len() > geometry::MAX_PLACEMENTS {
            return Err(super::SceneResourceLimit.into());
        }
    }
    *placements = output;
    Ok(())
}

fn pixel_bounds(rect: Rect, size: Size) -> geometry::Rect {
    geometry::Rect {
        x: u32::from(rect.x) * size.cell_width,
        y: u32::from(rect.y) * size.cell_height,
        width: u32::from(rect.width) * size.cell_width,
        height: u32::from(rect.height) * size.cell_height,
    }
}

fn clip_projection(
    p: geometry::Projection,
    cover: geometry::Rect,
    size: Size,
    underlay: bool,
    mut emit: impl FnMut(geometry::Projection),
) {
    if underlay && p.z < 0 {
        emit(p);
        return;
    }
    let geometry::Rect { x, y, width, height } = p.pixel_bounds(size);
    let left = x.max(cover.x);
    let top = y.max(cover.y);
    let right = (x + width).min(cover.x + cover.width);
    let bottom = (y + height).min(cover.y + cover.height);
    if right <= left || bottom <= top {
        emit(p);
        return;
    }
    if underlay && left == x && top == y && right == x + width && bottom == y + height {
        emit(geometry::Projection { z: p.z + i32::MIN / 2, ..p });
        return;
    }
    let fragments = [
        (x, y, width, top - y),
        (x, bottom, width, y + height - bottom),
        (x, top, left - x, bottom - top),
        (right, top, x + width - right, bottom - top),
        (left, top, if underlay { right - left } else { 0 }, bottom - top),
    ];
    for (part, (fx, fy, fw, fh)) in fragments.into_iter().enumerate() {
        if fw == 0 || fh == 0 {
            continue;
        }
        let mut fragment = p;
        if part == 4 {
            fragment.z += i32::MIN / 2;
        }
        fragment.col = fx / size.cell_width;
        fragment.row = fy / size.cell_height;
        fragment.offset_x = fx % size.cell_width;
        fragment.offset_y = fy % size.cell_height;
        fragment.cells = None;
        if p.derived.is_none() && p.cells.is_none() {
            fragment.source = geometry::Rect {
                x: p.source.x + fx - x,
                y: p.source.y + fy - y,
                width: fw,
                height: fh,
            };
        } else {
            let base = p.derived.unwrap_or(geometry::DerivedKey {
                image: p.image,
                source: p.source,
                width,
                height,
                visible: geometry::Rect { x: 0, y: 0, width, height },
            });
            let key = geometry::DerivedKey {
                visible: geometry::Rect {
                    x: base.visible.x + fx - x,
                    y: base.visible.y + fy - y,
                    width: fw,
                    height: fh,
                },
                ..base
            };
            fragment.derived = Some(key);
            fragment.source = geometry::Rect { x: 0, y: 0, width: fw, height: fh };
        }
        geometry::reuse_constant_axes(&mut fragment, size);
        emit(fragment);
    }
}

fn subtract(rect: Rect, cover: Rect) -> Vec<Rect> {
    let left = rect.x.max(cover.x);
    let top = rect.y.max(cover.y);
    let right = (rect.x + rect.width).min(cover.x + cover.width);
    let bottom = (rect.y + rect.height).min(cover.y + cover.height);
    if right <= left || bottom <= top {
        return vec![rect];
    }
    [
        (rect.x, rect.y, rect.width, top - rect.y),
        (rect.x, bottom, rect.width, rect.y + rect.height - bottom),
        (rect.x, top, left - rect.x, bottom - top),
        (right, top, rect.x + rect.width - right, bottom - top),
    ]
    .into_iter()
    .filter(|(_, _, w, h)| *w > 0 && *h > 0)
    .map(|(x, y, width, height)| Rect {
        x,
        y,
        width,
        height,
    })
    .collect()
}
fn blank_cell() -> &'static Cell {
    static BLANK: std::sync::LazyLock<Cell> = std::sync::LazyLock::new(|| Cell {
        text: " ".into(),
        width: 1,
        style: default_style(),
        hyperlink: None,
    });
    &BLANK
}
fn erase_glyph_boundaries(cells: &mut [Cell], start: usize, end: usize, style: &Style) {
    if start >= end || start >= cells.len() {
        return;
    }
    let end = end.min(cells.len());
    let mut left = start;
    while left > 0 && cells[left].width == 0 {
        left -= 1;
    }
    let mut right = end;
    while right < cells.len() && cells[right].width == 0 {
        right += 1;
    }
    let (before, after) = cells.split_at_mut(end);
    for cell in before[left..start].iter_mut().chain(after[..right - end].iter_mut()) {
        cell.text.clear();
        cell.text.push(' ');
        cell.width = 1;
        cell.style.clone_from(style);
        cell.hyperlink = None;
    }
}
/// Replace cells inside the frame-clipped rectangle with unadorned default-colored spaces.
/// Any existing glyph intersected by the rectangle is erased in full; images and cursor are unchanged.
pub fn clear(frame: &mut Frame, rect: Rect) {
    let mut style = default_style();
    style.foreground = frame.foreground;
    style.background = frame.background;
    for row in frame
        .rows
        .iter_mut()
        .skip(rect.y as usize)
        .take(rect.height as usize)
    {
        let start = usize::from(rect.x);
        let end = start.saturating_add(usize::from(rect.width));
        erase_glyph_boundaries(&mut row.cells, start, end, &style);
        for cell in row
            .cells
            .iter_mut()
            .skip(rect.x as usize)
            .take(rect.width as usize)
        {
            if cell.text != " "
                || cell.width != 1
                || cell.style != style
                || cell.hyperlink.is_some()
            {
                cell.text.clear();
                cell.text.push(' ');
                cell.width = 1;
                cell.style.clone_from(&style);
                cell.hyperlink = None;
            }
        }
    }
}
/// Surface colors the host already shows natively, prepared once per surface.
struct NativeColors {
    foreground: bool,
    background: bool,
    palette: [bool; 16],
}
fn effective_style(
    style: &Style,
    frame: &Frame,
    palette: PaletteOverride<'_>,
    native: &NativeColors,
    native_background: Option<[u8; 3]>,
) -> Style {
    let entry = |index| palette.entry(frame, index).copied();
    let resolve = |source: ColorSource, default: [u8; 3], fallback: [u8; 3]| match source {
        ColorSource::Default => default,
        ColorSource::Palette(index) => entry(usize::from(index)).unwrap_or(fallback),
        ColorSource::Rgb(rgb) => rgb,
    };
    let mut result = style.clone();
    result.foreground = resolve(
        style.foreground_source,
        palette.foreground.unwrap_or(frame.foreground),
        style.foreground,
    );
    result.background = resolve(
        style.background_source,
        palette.background.unwrap_or(frame.background),
        style.background,
    );
    result.underline_color = resolve(
        style.underline_source,
        result.foreground,
        style.underline_color,
    );
    // Resolve virtual pane palettes before mixing surfaces. Preserve native
    // ANSI encoding when the host entry matches; only virtual mismatches need
    // explicit RGB. Unresolved UI sources remain honest native ANSI indices.
    let projected_source = |source| match source {
        ColorSource::Palette(index) => match entry(usize::from(index)) {
            Some(rgb)
                if !native
                    .palette
                    .get(usize::from(index))
                    .copied()
                    .unwrap_or(false) =>
            {
                ColorSource::Rgb(rgb)
            }
            _ => source,
        },
        _ => source,
    };
    // Unknown host defaults intentionally remain native for canonical frames.
    // An explicit view override must instead take effect even without a probe,
    // unless it names the host's own default, which stays native.
    result.foreground_source =
        if palette.foreground.is_some()
            && !native.foreground
            && style.foreground_source == ColorSource::Default
        {
            ColorSource::Rgb(result.foreground)
        } else {
            projected_source(style.foreground_source)
        };
    result.background_source =
        if palette.background.is_some()
            && !native.background
            && style.background_source == ColorSource::Default
        {
            ColorSource::Rgb(result.background)
        } else {
            projected_source(style.background_source)
        };
    result.underline_source = projected_source(style.underline_source);
    if let Some(physical) = native_background
        && style.background_source == ColorSource::Default
    {
        result.background = physical;
        result.background_source = ColorSource::Default;
    }
    result
}
fn copy_cell(destination: &mut Cell, source: &Cell, style: &Style) {
    if destination.text != source.text
        || destination.width != source.width
        || destination.style != *style
        || destination.hyperlink != source.hyperlink
    {
        destination.text.clone_from(&source.text);
        destination.width = source.width;
        destination.style.clone_from(style);
        destination.hyperlink.clone_from(&source.hyperlink);
    }
}
type AnnotationInk = [([u8; 3], palette::LinLuma<palette::white_point::D65, f32>); 2];

fn inherit_annotation_colors(
    style: &mut Style,
    source: &Cell,
    underlay: &Cell,
    ink: Option<&AnnotationInk>,
    host: &ColorProbe,
) {
    let mut foreground = source.style.foreground_source == ColorSource::Default;
    let mut background = source.style.background_source == ColorSource::Default;
    if !foreground && !background {
        return;
    }
    if underlay.style.inverse {
        // Keep unknown native defaults in their original SGR color roles.
        std::mem::swap(&mut style.foreground, &mut style.background);
        std::mem::swap(&mut style.foreground_source, &mut style.background_source);
        std::mem::swap(&mut foreground, &mut background);
        style.inverse = !style.inverse;
    }
    if foreground {
        style.foreground = underlay.style.foreground;
        style.foreground_source = underlay.style.foreground_source;
    }
    if background {
        style.background = underlay.style.background;
        style.background_source = underlay.style.background_source;
    }
    if source.style.foreground_source == ColorSource::Default
        && source.style.background_source == ColorSource::Default
        && style.inverse == underlay.style.inverse
        && !source.text.trim().is_empty()
        && underlay.width != 0
        && underlay.text.trim().is_empty()
        && let Some(ink) = ink
    {
        let background = if underlay.style.inverse {
            underlay.style.foreground_source
        } else {
            underlay.style.background_source
        };
        let background = match background {
            ColorSource::Rgb(rgb) => Some(rgb),
            ColorSource::Palette(index) => host.palette.get(&usize::from(index)).copied(),
            ColorSource::Default => None,
        };
        if let Some(background) = background {
            let luminance = palette::Srgb::new(background[0], background[1], background[2])
                .into_format::<f32>()
                .relative_luminance();
            let (rgb, _) = if ink[0].1.relative_contrast(luminance) >= ink[1].1.relative_contrast(luminance) {
                ink[0]
            } else {
                ink[1]
            };
            if style.inverse {
                style.background = rgb;
                style.background_source = ColorSource::Rgb(rgb);
            } else {
                style.foreground = rgb;
                style.foreground_source = ColorSource::Rgb(rgb);
            }
        }
    }
}
fn compose_cells(
    canvas: &mut Frame,
    surface: &Surface<'_>,
    visible: &[Rect],
    host: &ColorProbe,
    physical_background: Option<[u8; 3]>,
) {
    if visible.is_empty() {
        return;
    }
    let palette = surface.palette.unwrap_or(PaletteOverride {
        foreground: None,
        background: None,
        palette: &[],
        preserve_ansi: 0,
    });
    // Prepare host/virtual color equality once per surface, not per cell.
    let native = NativeColors {
        foreground: palette.foreground == host.foreground,
        background: palette.background == host.background,
        palette: std::array::from_fn(|index| {
            palette
                .entry(surface.frame, index)
                .is_some_and(|rgb| host.palette.get(&index) == Some(rgb))
        }),
    };
    // Kitty draws below-background images only through cells left on the
    // physical default background, so such panes cannot carry a card color.
    let native_background = (matches!(surface.content, SurfaceContent::All | SurfaceContent::AdaptivePopup { .. })
        && surface
            .frame
            .placements
            .iter()
            .any(|p| p.layer == ImageLayer::BelowBackground))
    .then(|| {
        physical_background
            .or(host.background)
            .or(palette.background)
            .unwrap_or(surface.frame.background)
    });
    let blank = blank_cell();
    let mut blank_style = effective_style(
        &blank.style,
        surface.frame,
        palette,
        &native,
        native_background,
    );
    blank_style.faint |= surface.faint;
    let r = surface.rect;
    let annotation = matches!(surface.content, SurfaceContent::Annotation(_));
    let annotation_ink: Option<AnnotationInk> = (annotation
        && host.truecolor
        && (surface.palette.is_some() || host.foreground.is_some() && host.background.is_some()))
        .then(|| {
            [surface.frame.foreground, surface.frame.background].map(|rgb| {
                let luminance = palette::Srgb::new(rgb[0], rgb[1], rgb[2])
                    .into_format::<f32>()
                    .relative_luminance();
                (rgb, luminance)
            })
        });
    for clip in visible {
        let left = clip.x - r.x;
        let right = left + clip.width;
        for y in clip.y..clip.y + clip.height {
            let selection = surface
                .selection
                .binary_search_by_key(&(y - r.y), |span| span.row)
                .ok()
                .map(|index| &surface.selection[index]);
            let row = y - r.y;
            let begin = surface.search.partition_point(|span| span.row < row);
            let end = surface.search.partition_point(|span| span.row <= row);
            let search = &surface.search[begin..end];
            let mut search_index = 0;
            let target = &mut canvas.rows[y as usize].cells;
            let mut x = 0u16;
            for cell in surface
                .frame
                .rows
                .get((y - r.y) as usize)
                .into_iter()
                .flat_map(|row| &row.cells)
            {
                if cell.width == 0 {
                    continue;
                }
                let end = x.saturating_add(u16::from(cell.width));
                if x >= right {
                    break;
                }
                if end > left && x < right {
                    if x >= left && end <= right {
                        let mut style = effective_style(
                            &cell.style,
                            surface.frame,
                            palette,
                            &native,
                            native_background,
                        );
                        style.faint |= surface.faint;
                        while search_index < search.len() && search[search_index].end <= x {
                            search_index += 1;
                        }
                        annotate(&mut style, selection, &search[search_index..], x, end);
                        if annotation {
                            inherit_annotation_colors(
                                &mut style,
                                cell,
                                &target[(r.x + x) as usize],
                                annotation_ink.as_ref(),
                                host,
                            );
                        }
                        copy_cell(&mut target[(r.x + x) as usize], cell, &style);
                        for tail in x + 1..end {
                            let destination = &mut target[(r.x + tail) as usize];
                            if destination.width != 0
                                || !destination.text.is_empty()
                                || destination.style != style
                                || destination.hyperlink.is_some()
                            {
                                destination.text.clear();
                                destination.width = 0;
                                destination.style.clone_from(&style);
                                destination.hyperlink = None;
                            }
                        }
                    } else {
                        for column in x.max(left)..end.min(right) {
                            let destination = &mut target[(r.x + column) as usize];
                            let mut style = blank_style.clone();
                            if annotation {
                                inherit_annotation_colors(&mut style, blank, destination, annotation_ink.as_ref(), host);
                            }
                            copy_cell(destination, blank, &style);
                        }
                    }
                }
                x = end;
            }
            for column in x.max(left)..right {
                let mut style = blank_style.clone();
                while search_index < search.len() && search[search_index].end <= column {
                    search_index += 1;
                }
                annotate(
                    &mut style,
                    selection,
                    &search[search_index..],
                    column,
                    column + 1,
                );
                if annotation {
                    inherit_annotation_colors(
                        &mut style,
                        blank,
                        &target[(r.x + column) as usize],
                        annotation_ink.as_ref(),
                        host,
                    );
                }
                copy_cell(&mut target[(r.x + column) as usize], blank, &style);
            }
        }
    }
}

fn annotate(
    style: &mut Style,
    selection: Option<&SelectionSpan>,
    search: &[SearchSpan],
    start: u16,
    end: u16,
) {
    if selection.is_some_and(|span| span.start < end && span.end > start) {
        style.inverse = !style.inverse;
        return;
    }
    let mut matched = false;
    let mut selected = false;
    for span in search.iter().take_while(|span| span.start < end) {
        if span.end > start {
            matched = true;
            selected |= span.selected;
        }
    }
    if matched {
        // Preserve source colors, glyphs, hyperlinks and attributes. Underline
        // marks all results; inversion additionally identifies the chosen one.
        style.underline = style.underline.max(1);
        if selected {
            style.inverse = !style.inverse;
            style.bold = true;
        }
    }
}

fn resource_alias(
    aliases: &mut HashMap<((u64, u64), String, ImageKey), ImageKey>,
    next: &mut u32,
    scoped: ((u64, u64), String, ImageKey),
) -> Result<ImageKey> {
    Ok(match aliases.entry(scoped) {
        std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
        std::collections::hash_map::Entry::Vacant(entry) => {
            *next = next.checked_add(1).context("scene resource namespace exhausted")?;
            *entry.insert(ImageKey { id: *next, generation: 0 })
        }
    })
}

fn position_projection(
    mut p: geometry::Projection,
    rect: Rect,
    depth: i32,
) -> Result<geometry::Projection> {
    let band = if p.z < i32::MIN / 2 {
        i32::MIN
    } else if p.z < 0 {
        i32::MIN / 2
    } else {
        0
    };
    p.z = band.checked_add(depth).context("scene image depth capacity exhausted")?;
    p.col += u32::from(rect.x);
    p.row += u32::from(rect.y);
    Ok(p)
}

fn append_layer<'a>(
    composed: &mut geometry::Prepared<'a>,
    layer: geometry::Prepared<'a>,
    mut position: impl FnMut(geometry::Projection) -> Result<geometry::Projection>,
    mut alias: impl FnMut(ImageKey) -> Result<ImageKey>,
) -> Result<()> {
    let mut keys = HashMap::with_capacity(layer.images.len());
    for (key, image) in layer.images {
        let alias = alias(key)?;
        keys.insert(key, alias);
        composed.images.insert(alias, image);
    }
    for p in layer.placements {
        let mut p = position(p)?;
        p.image = keys[&p.image];
        if let Some(key) = &mut p.derived {
            key.image = keys[&key.image];
        }
        composed.placements.push(p);
    }
    Ok(())
}

fn compose_cell_artwork<'a>(
    prepared: &mut geometry::Prepared<'a>,
    mut image_count: usize,
    artwork: &'a CellArtwork,
    visible: &[Rect],
    depth: i32,
    canvas: &mut Frame,
    mut alias: impl FnMut(ImageKey) -> Result<ImageKey>,
) -> Result<()> {
    if visible.is_empty() || prepared.placements.len() >= geometry::MAX_PLACEMENTS {
        return Ok(());
    }
    let local = geometry::prepare(&artwork.frame, canvas.size)?;
    let mut mapped = HashMap::new();
    for &(rect, ref placements) in &artwork.groups {
        if prepared.placements.len() + placements.len() > geometry::MAX_PLACEMENTS
            || !visible.iter().any(|clip| {
                clip.contains(rect.x, rect.y)
                    && clip.contains(rect.x + rect.width - 1, rect.y)
            })
        {
            continue;
        }
        let cells = &mut canvas.rows[usize::from(rect.y)].cells
            [usize::from(rect.x)..usize::from(rect.x + rect.width)];
        if cells.iter().any(|cell| cell.width != 1) {
            continue;
        }
        // Guide masks are natural-size, so each placement projects to exactly
        // one on-screen image. Both halves of a junction are admitted together.
        let group = &local.placements[placements.clone()];
        let additional_images = group
            .iter()
            .enumerate()
            .filter(|&(index, p)| {
                !mapped.contains_key(&p.image)
                    && !group[..index].iter().any(|other| other.image == p.image)
            })
            .count();
        if image_count + additional_images > geometry::MAX_IMAGES {
            continue;
        }
        image_count += additional_images;
        for mut p in group.iter().copied() {
            let key = p.image;
            p.image = match mapped.entry(key) {
                std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let alias = alias(key)?;
                    prepared.images.insert(alias, local.images[&key]);
                    *entry.insert(alias)
                }
            };
            p.z += depth;
            prepared.placements.push(p);
        }
        for cell in cells {
            cell.text.clear();
            cell.text.push(' ');
        }
    }
    Ok(())
}

// The terminal paints a multicell with one style. Only replace the matching
// fallback and unadorned spaces whose visible background it can preserve.
fn scaled_underlay_matches(canvas: &Frame, glyph: ScaledGlyph) -> bool {
    let (left, right) = glyph.columns();
    let left = usize::from(left);
    let right = usize::from(right);
    let top = usize::from(glyph.y);
    let anchor = &canvas.rows[top].cells[left];
    let mut encoded = [0; 4];
    let encoded: &str = glyph.glyph.encode_utf8(&mut encoded);
    if u16::from(anchor.width) != glyph.width
        || anchor.text != encoded
        || anchor.hyperlink.is_some()
    {
        return false;
    }
    let background = |style: &Style| {
        if style.inverse {
            (style.foreground_source, style.foreground, true)
        } else {
            (style.background_source, style.background, false)
        }
    };
    let space = |cell: &Cell| {
        cell.width == 1
            && (cell.text.is_empty() || cell.text == " ")
            && cell.hyperlink.is_none()
            && cell.style.underline == 0
            && !cell.style.overline
            && !cell.style.strikethrough
            && background(&cell.style) == background(&anchor.style)
    };
    canvas.rows[top].cells[left + usize::from(glyph.width)..right]
        .iter()
        .all(space)
        && canvas.rows[top + 1..top + usize::from(glyph.scale)]
            .iter()
            .all(|row| row.cells[left..right].iter().all(space))
}

fn scaled_intersects_span(surface: &Surface<'_>, glyph: ScaledGlyph) -> bool {
    let (left, right) = glyph.columns();
    glyph.rows().any(|row| {
        let selection = surface.selection.binary_search_by_key(&row, |span| span.row);
        selection.is_ok_and(|index| {
            let span = &surface.selection[index];
            span.start < right && span.end > left
        }) || surface.search[surface.search.partition_point(|span| span.row < row)..]
            .iter()
            .take_while(|span| span.row == row && span.start < right)
            .any(|span| span.end > left)
    })
}

fn scaled_graphics_cover(
    p: &geometry::Projection,
    rect: Rect,
    size: Size,
    images: &HashMap<ImageKey, &Image>,
) -> bool {
    if p.z < 0 {
        return false;
    }
    let cw = u64::from(size.cell_width);
    let ch = u64::from(size.cell_height);
    let x = u64::from(p.col) * cw + u64::from(p.offset_x);
    let y = u64::from(p.row) * ch + u64::from(p.offset_y);
    let (right, bottom) = if let Some((cols, rows)) = p.cells {
        ((u64::from(p.col) + u64::from(cols)) * cw, (u64::from(p.row) + u64::from(rows)) * ch)
    } else {
        (x + u64::from(p.source.width), y + u64::from(p.source.height))
    };
    let left = x.max(u64::from(rect.x) * cw);
    let top = y.max(u64::from(rect.y) * ch);
    let r = right.min(u64::from(rect.x + rect.width) * cw);
    let b = bottom.min(u64::from(rect.y + rect.height) * ch);
    if left >= r || top >= b {
        return false;
    }

    // A straight border can stretch one atlas texel across a whole row of
    // cards. Its transparent padding is not a foreground obstruction. Read
    // only the intersecting strip, never decode or rasterize an image here.
    let (src, width, height, dx, dy) = if let Some(key) = p.derived {
        (key.source, u64::from(key.width), u64::from(key.height),
         u64::from(key.visible.x), u64::from(key.visible.y))
    } else {
        (p.source, right - x, bottom - y, 0, 0)
    };
    if src.width != 1 && src.height != 1 {
        return true;
    }
    let image = images[&p.image];
    if !matches!(image.format, PixelFormat::Rgba | PixelFormat::GrayAlpha) {
        return true;
    }
    let texels = |n: u32, dest: u64, from: u64, to: u64| match n {
        1 => Some(0..1),
        n if u64::from(n) == dest => Some(from as u32..to as u32),
        _ => None,
    };
    let Some(xs) = texels(src.width, width, dx + left - x, dx + r - x) else { return true };
    let Some(mut ys) = texels(src.height, height, dy + top - y, dy + b - y) else { return true };
    let channels = image.format.bytes_per_pixel();
    ys.any(|row| xs.clone().any(|col| {
        let pixel = ((src.y + row) as usize * image.width as usize) + (src.x + col) as usize;
        image.pixels[(pixel + 1) * channels - 1] != 0
    }))
}

fn scaled_overlaps(earlier: &[ScaledGlyph], glyph: ScaledGlyph) -> bool {
    let (_, right) = glyph.columns();
    (glyph.y.saturating_sub(ScaledGlyph::MAX_SCALE - 1)..=glyph.y).any(|row| {
        let end = earlier.partition_point(|old| old.position() < (row, right));
        earlier[..end]
            .iter()
            .rev()
            .take_while(|old| old.y == row && old.columns().1 > glyph.x)
            .any(|old| old.rows().contains(&glyph.y))
    })
}

fn compose_scaled_glyphs(
    output: &mut Vec<ScaledGlyph>,
    offer: (&str, &[ScaledGlyph]),
    scene: &Scene<'_>,
    canvas: &Frame,
    prepared: &geometry::Prepared<'_>,
) {
    let (id, glyphs) = offer;
    let Some(index) = scene.surfaces.iter().rposition(|surface| surface.id == id) else {
        return;
    };
    let surface = &scene.surfaces[index];
    let Some(clip) = surface.interaction_rect() else {
        return;
    };
    let width = surface.rect.width.min(surface.frame.size.cols);
    let height = surface.rect.height.min(surface.frame.size.rows);
    for &source in glyphs {
        for scale in (ScaledGlyph::MIN_SCALE..=source.scale).rev() {
            let source = ScaledGlyph { scale, ..source };
            let bounds = source.bounds();
            if bounds.x + bounds.width > width
                || bounds.y + bounds.height > height
                || scaled_intersects_span(surface, source)
            {
                continue;
            }
            let glyph = ScaledGlyph {
                x: source.x + surface.rect.x,
                y: source.y + surface.rect.y,
                ..source
            };
            let rect = glyph.bounds();
            if clip.contains(rect.x, rect.y)
                && clip.contains(rect.x + rect.width - 1, rect.y + rect.height - 1)
                && !scene.surfaces[index + 1..]
                    .iter()
                    .filter_map(Surface::cell_rect)
                    .any(|cover| intersects(rect, cover))
                && scaled_underlay_matches(canvas, glyph)
                && !prepared.placements.iter().any(|p| scaled_graphics_cover(p, rect, scene.size, &prepared.images))
            {
                output.push(glyph);
                break;
            }
        }
    }
    // Both admission and physical damage use nonoverlapping blocks in row order.
    output.sort_unstable_by_key(|glyph| (glyph.position(), std::cmp::Reverse(glyph.scale), glyph.glyph));
    let mut accepted = 0;
    for i in 0..output.len() {
        let mut glyph = output[i];
        let earlier = &output[..accepted];
        if scaled_overlaps(earlier, glyph) {
            if glyph.scale == ScaledGlyph::MIN_SCALE {
                continue;
            }
            glyph.scale = ScaledGlyph::MIN_SCALE;
            if scaled_overlaps(earlier, glyph) {
                continue;
            }
        }
        output[accepted] = glyph;
        accepted += 1;
    }
    output.truncate(accepted);
}

/// Retained scene compositor for one physical terminal and its generation-scoped image resources.
#[derive(Default)]
pub struct Renderer {
    aliases: HashMap<((u64, u64), String, ImageKey), ImageKey>,
    resource_namespace: (u64, u64),
    scoped_surfaces: HashSet<String>,
    next_alias: u32,
    canvas: Option<Frame>,
    layout: Vec<(String, Rect, bool, Option<Rect>)>,
    visible: Vec<Vec<Rect>>,
    presented_pixels: Vec<usize>,
    pixel_scratch: Vec<usize>,
    /// Adaptive popups that gave their outline rows back.
    reduced: Vec<usize>,
    hits_changed: bool,
    scaled: Vec<ScaledGlyph>,
}
impl Renderer {
    /// Scope the named surfaces' images by attachment and generation, preserving hit identities.
    /// Unlisted surfaces use the terminal-global namespace; keep the selected scope stable
    /// while its resources remain valid.
    pub fn set_resource_namespace<'a>(
        &mut self,
        attachment: u64,
        generation: u64,
        surfaces: impl IntoIterator<Item = &'a str>,
    ) {
        self.resource_namespace = (attachment, generation);
        self.scoped_surfaces.clear();
        self.scoped_surfaces
            .extend(surfaces.into_iter().map(str::to_owned));
    }

    /// Capture the last successfully rendered scene's hits, excluding live
    /// views that were not admitted. Pass the same scene that was rendered.
    pub fn hit_map(&self, scene: &Scene<'_>) -> HitMap {
        scene.capture_hits(
            |index| self.pixel_view_presented(index),
            |index| self.reduced.contains(&index),
        )
    }

    /// Whether this layer index had visible live pixels in the last successful
    /// render. A limit notice never admits input to that view.
    pub fn pixel_view_presented(&self, index: usize) -> bool {
        self.presented_pixels.binary_search(&index).is_ok()
    }

    /// Whether the last successful draw changed admitted live layers or the rows an
    /// adaptive popup keeps.
    /// Use the current scene to rebuild hits if the indices or layout changed.
    pub fn hits_changed(&self) -> bool {
        self.hits_changed
    }

    /// Compose layers and emit text damage, image changes and cursor state through `out`.
    ///
    /// Reuse this renderer and guard for the same physical terminal. Image keys must change
    /// when their pixels change. Rejects out-of-scene surfaces, invalid scene data, resource
    /// limits and output failures; an error may leave partial output and retained state.
    pub fn render(
        &mut self,
        out: &mut impl Write,
        scene: &Scene<'_>,
        host: &ColorProbe,
        terminal: &mut TerminalGuard,
    ) -> Result<()> {
        self.render_with_cell_artwork(out, scene, host, terminal, None, None)
    }

    /// Render a scene with optional artwork and enlarged glyphs over retained fallback cells.
    ///
    /// If an optional group is clipped or exceeds the composed image or
    /// placement budget, its text survives. Ordinary scene validation is unchanged.
    /// Scaled glyphs are local to the named cell surface. The caller must put
    /// the ordinary glyph at the same anchor. On verified hosts a three-times
    /// offer falls back to double-size, then ordinary, when cells in the block
    /// are clipped, covered, selected, or have incompatible content or colors.
    /// A composed-placement overflow reports [`SCENE_RESOURCE_LIMIT_ERROR`] before output.
    /// Optional graphics surfaces report [`SceneResourceLimit`] instead of
    /// exceeding that budget or displacing live pixel views.
    pub fn render_with_cell_artwork(
        &mut self,
        out: &mut impl Write,
        scene: &Scene<'_>,
        host: &ColorProbe,
        terminal: &mut TerminalGuard,
        artwork: Option<&CellArtwork>,
        scaled: Option<(&str, &[ScaledGlyph])>,
    ) -> Result<()> {
        let mut presented_pixels = std::mem::take(&mut self.pixel_scratch);
        presented_pixels.clear();
        let artwork = artwork.filter(|art| {
            !art.groups.is_empty() && art.frame.size == scene.size && host.graphics.supported()
        });
        let mut artwork_cells = None;
        let mut artwork_depth = None;
        for surface in &scene.surfaces {
            let r = surface.rect;
            if u32::from(r.x) + u32::from(r.width) > u32::from(scene.size.cols)
                || u32::from(r.y) + u32::from(r.height) > u32::from(scene.size.rows)
            {
                bail!("surface outside scene");
            }
        }
        let changed = self
            .canvas
            .as_ref()
            .is_none_or(|canvas| canvas.size != scene.size)
            || self.layout.len() != scene.surfaces.len()
            || self.layout.iter().zip(&scene.surfaces).any(
                |((id, rect, annotation, cells), surface)| {
                    id != surface.id
                        || *rect != surface.rect
                        || *annotation != matches!(surface.content, SurfaceContent::Annotation(_))
                        || *cells != surface.cell_rect()
                },
            );
        if changed {
            self.layout = scene
                .surfaces
                .iter()
                .map(|s| {
                    (
                        s.id.to_owned(),
                        s.rect,
                        matches!(s.content, SurfaceContent::Annotation(_)),
                        s.cell_rect(),
                    )
                })
                .collect();
            let screen = Rect { x: 0, y: 0, width: scene.size.cols, height: scene.size.rows };
            self.visible = (0..scene.surfaces.len())
                .map(|index| scene.uncovered(index, screen, None))
                .collect();
        }
        let canvas = self.canvas.get_or_insert_with(|| blank(scene.size));
        if canvas.size != scene.size {
            *canvas = blank(scene.size);
        }
        if changed {
            clear(
                canvas,
                Rect {
                    x: 0,
                    y: 0,
                    width: scene.size.cols,
                    height: scene.size.rows,
                },
            );
        }
        canvas.cursor.visible = false;
        // No owner (or a clipped owner) must not reuse a previous surface's
        // hidden anchor. Out-of-bounds coordinates carry no physical position.
        canvas.cursor.x = scene.size.cols;
        canvas.cursor.y = scene.size.rows;
        let mut prepared = geometry::Prepared {
            images: HashMap::new(),
            original: HashSet::new(),
            derived: HashSet::new(),
            placements: Vec::new(),
        };
        let mut optional_placements = false;
        let mut retained = HashSet::new();
        let mut alias = |id: &str, key| {
            let namespace = if self.scoped_surfaces.contains(id) {
                self.resource_namespace
            } else {
                (0, 0)
            };
            let scoped = (namespace, id.to_owned(), key);
            retained.insert(scoped.clone());
            resource_alias(&mut self.aliases, &mut self.next_alias, scoped)
        };
        let mut live_pixels = Vec::new();
        let mut adaptive = Vec::new();
        let mut cursor_owner = None;
        // Native image depth is pane-local. Preserve each Kitty text/background
        // band, but rank images by scene layer before their local depth so a
        // pane cannot paint over a later transparent effect with an extreme z.
        // Each surface owns a fixed depth slot, so adding placements within one
        // surface never shifts unrelated later surfaces; local order still
        // preserves scene ordering when an above-text fragment is demoted.
        const SURFACE_DEPTH_STRIDE: i32 = 8192;
        for (index, surface) in scene.surfaces.iter().enumerate() {
            let r = surface.rect;
            if r.width == 0 || r.height == 0 {
                continue;
            }
            let base_depth = i32::try_from(index)
                .ok()
                .and_then(|index| index.checked_mul(SURFACE_DEPTH_STRIDE))
                .context("scene image depth capacity exhausted")?;
            if let Some(art) = artwork {
                if surface.id == art.text && surface.content == SurfaceContent::Cells
                    && r == (Rect { x: 0, y: 0, width: scene.size.cols, height: scene.size.rows })
                {
                    artwork_cells = Some(index);
                }
                if surface.id == art.before && artwork_cells.is_some() && artwork_depth.is_none() {
                    artwork_depth = Some(base_depth.saturating_sub(1));
                }
            }
            if let Some(cover) = surface.cell_rect() {
                if matches!(surface.content, SurfaceContent::AdaptivePopup { .. })
                    && !popup_perimeter::covers_image(scene, index, &prepared.placements)
                {
                    adaptive.push(index);
                }
                if matches!(surface.content, SurfaceContent::CellsWithUnderlay(_)) {
                    clip_projections(&mut prepared.placements, cover, scene.size, true)?;
                } else {
                    occlude(&mut prepared.placements, cover, scene.size)?;
                }
                compose_cells(
                    canvas,
                    surface,
                    &self.visible[index],
                    host,
                    terminal.background.surface(),
                );
            }
            if surface.focused && surface.interaction_rect().is_some() {
                let cursor = &surface.frame.cursor;
                let x = cursor.x.saturating_add(r.x);
                let y = cursor.y.saturating_add(r.y);
                if cursor.x < r.width
                    && cursor.y < r.height
                    && surface.cell_rect().is_some_and(|rect| rect.contains(x, y))
                {
                    // A passive plate may cover the owner's cells without
                    // owning focus. Keep its logical position for hidden
                    // cursor trails; only the visible glyph is occluded.
                    canvas.cursor.clone_from(cursor);
                    canvas.cursor.x = x;
                    canvas.cursor.y = y;
                    cursor_owner = Some(index);
                } else {
                    cursor_owner = None;
                    canvas.cursor.visible = false;
                    canvas.cursor.x = scene.size.cols;
                    canvas.cursor.y = scene.size.rows;
                }
            }
            if matches!(
                surface.content,
                SurfaceContent::Cells
                    | SurfaceContent::CellsClipped(_)
                    | SurfaceContent::CellsWithUnderlay(_)
                    | SurfaceContent::Annotation(_)
            ) {
                continue;
            }
            if matches!(surface.content, SurfaceContent::LivePixels(_)) {
                live_pixels.push((index, base_depth));
                continue;
            }
            let mut local = geometry::prepare(surface.frame, r.size(scene.size))?;
            if matches!(surface.content, SurfaceContent::OptionalGraphics)
                && !local.placements.is_empty()
            {
                optional_placements = true;
            }
            if !local.placements.is_sorted_by_key(|p| p.z) {
                local.placements.sort_by_key(|p| p.z);
            }
            let mut local_depth = 0_i32;
            append_layer(
                &mut prepared,
                local,
                |p| {
                    local_depth = local_depth
                        .checked_add(1)
                        .context("scene image depth capacity exhausted")?;
                    let depth = base_depth
                        .checked_add(local_depth)
                        .context("scene image depth capacity exhausted")?;
                    position_projection(p, r, depth)
                },
                |key| alias(surface.id, key),
            )?;
        }
        let has_live_pixels = !live_pixels.is_empty();
        let mut images_used = if has_live_pixels {
            prepared.placements.iter().map(|p| p.image).collect::<HashSet<_>>().len()
        } else {
            prepared.images.len()
        };
        use live_pixel_admission::{Choice, Offer};
        let available = PixelBudget::MAX.remaining(PixelBudget {
            images: images_used,
            placements: prepared.placements.len(),
        });
        let mut offers = live_pixels
            .into_iter()
            .map(|(index, depth)| Offer::new(scene, index, depth + 1))
            .collect::<Result<Vec<_>>>()?;
        let prior = if live_pixel_admission::all_fit(&offers, available) {
            Vec::new()
        } else {
            offers.iter().map(|offer| offer.view.previous()).collect()
        };
        let choices = live_pixel_admission::select(&mut offers, &prior, available)?;
        if optional_placements
            && choices.iter().any(|(choice, _)| {
                matches!(choice, Choice::Limit | Choice::Pending)
            })
        {
            return Err(super::SceneResourceLimit.into());
        }
        let mut publications = Vec::new();
        for (offer, (choice, pressure)) in offers.iter().zip(choices) {
            let index = offer.index;
            let (layer, current) = match choice {
                Choice::Limit => {
                    live_pixel_admission::show_limit(canvas, scene, index, &self.visible[index]);
                    publications.push((offer.view, false, pressure));
                    continue;
                }
                Choice::Pending => {
                    publications.push((offer.view, false, pressure));
                    continue;
                }
                Choice::Previous(layer) => (layer, false),
                Choice::Latest(layer) => (layer, true),
            };
            let (view, cost) = layer;
            let visible = !view.placements.is_empty();
            if visible {
                presented_pixels.push(index);
            }
            publications.push((offer.view, current && visible, pressure));
            images_used += cost.images;
            append_layer(&mut prepared, view, Ok, |key| alias(scene.surfaces[index].id, key))?;
        }
        if let (Some(art), Some(index), Some(depth)) = (artwork, artwork_cells, artwork_depth) {
            compose_cell_artwork(
                &mut prepared,
                images_used,
                art,
                &self.visible[index],
                depth,
                canvas,
                |key| {
                    let scoped = ((0, 0), art.text.to_owned(), key);
                    retained.insert(scoped.clone());
                    resource_alias(&mut self.aliases, &mut self.next_alias, scoped)
                },
            )?;
        }
        let mut reduced = Vec::new();
        for index in adaptive {
            if popup_perimeter::adapt(
                canvas,
                &scene.surfaces[index],
                &self.visible[index],
                &prepared.placements,
                host,
                |canvas, y| {
                    let row = Rect { x: 0, y, width: scene.size.cols, height: 1 };
                    clear(canvas, row);
                    for (lower, surface) in scene.surfaces.iter().enumerate() {
                        if lower != index {
                            let clips = scene.uncovered(lower, row, Some(index));
                            compose_cells(canvas, surface, &clips, host, terminal.background.surface());
                        }
                    }
                },
            ) {
                reduced.push(index);
            }
        }
        if let Some(owner) = cursor_owner {
            let (x, y) = (canvas.cursor.x, canvas.cursor.y);
            canvas.cursor.visible &= !scene.surfaces.iter().enumerate().skip(owner + 1).any(
                |(index, surface)| {
                    surface.interaction_rect().is_some_and(|rect| {
                        if reduced.contains(&index) { popup_perimeter::kept(rect) } else { rect }
                            .contains(x, y)
                    })
                },
            );
        }
        if has_live_pixels && prepared.images.len() > geometry::MAX_IMAGES {
            // Keep occluded resources warm while they fit, but never let
            // inactive textures displace visible content.
            let active: HashSet<_> = prepared.placements.iter().map(|p| p.image).collect();
            prepared.images.retain(|key, _| active.contains(key));
        }
        self.aliases.retain(|key, alias| retained.contains(key) && prepared.images.contains_key(alias));
        // Rebuild visible resource requirements after layer clipping. The renderer
        // may retain bounded inactive projections only while their source survives.
        prepared.original.clear();
        prepared.derived.clear();
        for (index, p) in prepared.placements.iter_mut().enumerate() {
            p.placement_id = index + 1;
            if let Some(key) = p.derived {
                prepared.derived.insert(key);
            } else {
                prepared.original.insert(p.image);
            }
        }
        if prepared.images.len() > geometry::MAX_IMAGES
            || prepared.placements.len() > geometry::MAX_PLACEMENTS
        {
            return Err(super::SceneResourceLimit.into());
        }
        self.scaled.clear();
        if let Some(offer) = scaled.filter(|(_, glyphs)| !glyphs.is_empty())
            && terminal.supports_scaled_text()
        {
            compose_scaled_glyphs(&mut self.scaled, offer, scene, canvas, &prepared);
        }
        draw_prepared(
            out,
            canvas,
            scene.size,
            "",
            host,
            PhysicalTarget {
                background: terminal.background.surface(),
                graphics: &mut terminal.graphics,
                scaled: &self.scaled,
            },
            prepared,
        )?;
        for (view, current, pressure) in publications {
            if current {
                view.submitted_current();
            }
            view.set_pressure(pressure);
        }
        self.hits_changed = self.presented_pixels != presented_pixels || self.reduced != reduced;
        self.reduced = reduced;
        self.pixel_scratch = std::mem::replace(&mut self.presented_pixels, presented_pixels);
        Ok(())
    }
}

#[cfg(test)]
mod scene_tests {
    use super::*;
    use crate::overlay::{PointerPhase, PointerRoute};
    use bkpr_protocol::MouseButton;

    #[test]
    fn live_pixels_are_admitted_whole_after_terminal_graphics_and_recover() {
        let size = Size { cols: 62, rows: 2, cell_width: 8, cell_height: 16 };
        let rect = |x, width| Rect { x, y: 0, width, height: 2 };
        let ordinary = rect(0, 5);
        let left = rect(5, 16);
        let right = rect(21, 32);
        let right_small = rect(21, 16);
        let fit_view = |bounds: Rect| {
            let source = (u32::from(bounds.width) * size.cell_width, 32);
            let fit = crate::pixel_view::Fit::new(source, bounds.size(size)).unwrap();
            let mut view = crate::pixel_view::View::new(fit);
            let mut damage = crate::pixel_view::TileDamage::new(fit);
            damage.set_fixed(true);
            let baseline = damage
                .rasterize(&vec![255; (source.0 * source.1 * 4) as usize], PixelFormat::Rgba, 1)
                .unwrap().expect("baseline pixels");
            view.apply(baseline, &mut Vec::new());
            view
        };
        let a = fit_view(left);
        let b = fit_view(right);
        let mut mounted = graphics_frame(right.size(size));
        assert!(b.mount(&mut mounted, (0, 0)));
        let small = fit_view(right_small);
        let mut host = ColorProbe::default();
        let query = host.graphics.begin();
        let id = std::str::from_utf8(&query).unwrap().split("i=").nth(1).unwrap().split(',').next().unwrap();
        host.feed(format!("graphics;Gi={id};OK").as_bytes());

        for (images, placements) in [(geometry::MAX_IMAGES - 2, geometry::MAX_IMAGES - 2), (1, geometry::MAX_PLACEMENTS - 2)] {
            let mut pane = blank(ordinary.size(size));
            text(&mut pane, 2, 0, "OK", false);
            pane.images.extend((1..=images as u32).map(|id| Arc::new(Image {
                id, generation: 1, width: 1, height: 1,
                format: PixelFormat::Rgba, pixels: vec![8, 24, 48, 255], source: None,
            })));
            pane.placements.extend((0..placements).map(|i| Placement {
                image_id: (i % images + 1) as u32, generation: 1, placement_id: i as u32 + 1,
                col: i32::from(i + 1 == placements), row: 0, offset_x: 0, offset_y: 0,
                width: 1, height: 1, source_x: 0, source_y: 0, source_width: 1, source_height: 1,
                layer: ImageLayer::BelowText, z: -1,
            }));
            let empty = graphics_frame(size);
            let surface = |id, frame, bounds, content| Surface {
                id, frame, rect: bounds, content, palette: None, selection: &[], search: &[],
                focused: false, faint: false,
            };
            let mut scene = Scene {
                size,
                surfaces: vec![
                    surface("terminal", &pane, ordinary, SurfaceContent::All),
                    a.surface("left", left, size, &host).unwrap(),
                    b.mounted_surface("right", right, &mounted, host.background, host.foreground).unwrap(),
                ],
            };
            let mut renderer = Renderer::default();
            let mut terminal = terminal();
            let draw = |renderer: &mut Renderer, terminal: &mut TerminalGuard, scene: &Scene<'_>| {
                let mut out = Vec::new();
                renderer.render(&mut out, scene, &host, terminal).unwrap();
                out
            };

            let out = draw(&mut renderer, &mut terminal, &scene);
            assert!(String::from_utf8_lossy(&out).contains("Graphics limit reached"));
            assert_eq!(terminal.graphics.image_ids.len(), images + 1);
            let hits = renderer.hit_map(&scene);
            assert_eq!(hits.hit_test(2, 0), Some("terminal"));
            assert!(a.source_at("left", &hits, left.x, 0).is_some());
            assert!(b.source_at("right", &hits, right.x, 0).is_none());
            assert_eq!(hits.hit_test(right.x, 0), None);

            // Only the terminal's final image is hidden. Admit the entire
            // second view without throwing away the other terminal images.
            scene.surfaces.push(surface("popup", &empty, rect(1, 1), SurfaceContent::Cells));
            draw(&mut renderer, &mut terminal, &scene);
            let hits = renderer.hit_map(&scene);
            assert!(b.source_at("right", &hits, right.x, 0).is_some());
            assert!(b.source_at("right", &hits, right.x + 31, 0).is_some());
            assert_eq!(hits.hit_test(1, 0), Some("popup"));

            scene.surfaces.pop();
            scene.surfaces[2] = small.surface("right", right_small, size, &host).unwrap();
            draw(&mut renderer, &mut terminal, &scene);
            assert!(renderer.pixel_view_presented(2));
            if placements > images {
                // A popup splits one live tile into two actual placements.
                scene.surfaces.push(surface("divider", &empty, rect(right.x + 4, 1), SurfaceContent::Cells));
                draw(&mut renderer, &mut terminal, &scene);
                assert_eq!(renderer.hit_map(&scene).hit_test(right.x, 0), None);
                scene.surfaces.pop();
                draw(&mut renderer, &mut terminal, &scene);
                assert!(small.source_at("right", &renderer.hit_map(&scene), right.x, 0).is_some());
            }
        }
    }

    #[test]
    fn appended_overlay_placements_keep_unrelated_surfaces_stable() {
        let size = Size {
            cols: 20,
            rows: 4,
            cell_width: 8,
            cell_height: 16,
        };
        let image = |id, color| {
            Arc::new(Image {
                id,
                generation: 1,
                width: 1,
                height: 1,
                format: PixelFormat::Rgba,
                pixels: vec![color, color, color, 255],
                source: None,
            })
        };
        let placement = |image_id, col, row, placement_id| Placement {
            image_id,
            generation: 1,
            placement_id,
            col,
            row,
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
        };
        let mut chrome = graphics_frame(size);
        let mut later = graphics_frame(size);
        chrome.images.push(image(1, 20));
        chrome.placements.push(placement(1, 0, 0, 1));
        later.images.push(image(2, 40));
        later.placements.push(placement(2, 0, 1, 1));
        let full = Rect {
            x: 0,
            y: 0,
            width: size.cols,
            height: size.rows,
        };
        let surface = |id, frame| Surface {
            id,
            frame,
            rect: full,
            palette: None,
            selection: &[],
            search: &[],
            focused: false,
            faint: false,
            content: SurfaceContent::Graphics,
        };
        let host = ColorProbe::default();
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        let first_chrome = chrome.clone();
        let mut first = Vec::new();
        {
            let scene = Scene {
                size,
                surfaces: vec![
                    surface("chrome", &first_chrome),
                    surface("later", &later),
                ],
            };
            renderer.render(&mut first, &scene, &host, &mut terminal).unwrap();
        }
        let first_text = String::from_utf8_lossy(&first);
        let physical_id = |pid: &str| -> u32 {
            first_text
                .split("\x1b_Ga=p,i=")
                .skip(1)
                .find_map(|chunk| {
                    let (id, rest) = chunk.split_once(",p=")?;
                    let (found, _) = rest.split_once(',')?;
                    (found == pid).then(|| id.parse().unwrap())
                })
                .unwrap()
        };
        let chrome_id = physical_id("1");
        let later_id = physical_id("2");
        chrome.images.push(image(3, 60));
        chrome.placements.push(placement(3, 1, 0, 2));
        let mut second = Vec::new();
        {
            let scene = Scene {
                size,
                surfaces: vec![surface("chrome", &chrome), surface("later", &later)],
            };
            renderer.render(&mut second, &scene, &host, &mut terminal).unwrap();
        }
        let text = String::from_utf8_lossy(&second);
        assert!(!text.contains(&format!("\x1b_Ga=d,d=i,i={chrome_id}")));
        assert!(!text.contains(&format!("\x1b_Ga=d,d=i,i={later_id}")));
        assert!(!text.contains(&format!("\x1b_Ga=d,d=i,i={chrome_id},p=1")));
        assert!(!text.contains(&format!("\x1b_Ga=d,d=i,i={later_id},p=2")));
        assert!(!text.contains(&format!("\x1b_Ga=p,i={chrome_id},p=1,")));
        assert!(!text.contains(&format!("\x1b_Ga=p,i={later_id},p=2,")));
        assert!(text.contains(",p=3,"));
        assert_eq!(terminal.graphics.projections.len(), 3);
        let mut third = Vec::new();
        {
            let scene = Scene {
                size,
                surfaces: vec![
                    surface("chrome", &first_chrome),
                    surface("later", &later),
                ],
            };
            renderer.render(&mut third, &scene, &host, &mut terminal).unwrap();
        }
        let text = String::from_utf8_lossy(&third);
        assert!(!text.contains(&format!("\x1b_Ga=d,d=i,i={chrome_id}")));
        assert!(!text.contains(&format!("\x1b_Ga=d,d=i,i={later_id}")));
        assert!(!text.contains(&format!("\x1b_Ga=p,i={chrome_id},p=1,")));
        assert!(!text.contains(&format!("\x1b_Ga=p,i={later_id},p=2,")));
        assert_eq!(terminal.graphics.projections.len(), 2);
    }

    #[test]
    fn text_only_redraw_preserves_physical_ids_for_later_removal() {
        let size = Size {
            cols: 20,
            rows: 4,
            cell_width: 8,
            cell_height: 16,
        };
        let image = |id, color| {
            Arc::new(Image {
                id,
                generation: 1,
                width: 1,
                height: 1,
                format: PixelFormat::Rgba,
                pixels: vec![color, color, color, 255],
                source: None,
            })
        };
        let placement = |image_id, col, row, placement_id| Placement {
            image_id,
            generation: 1,
            placement_id,
            col,
            row,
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
        };
        let mut chrome = graphics_frame(size);
        chrome.images.push(image(1, 20));
        chrome.images.push(image(3, 60));
        chrome.placements.push(placement(3, 1, 0, 1));
        chrome.placements.push(placement(1, 0, 0, 2));
        let mut later = graphics_frame(size);
        later.images.push(image(2, 40));
        later.placements.push(placement(2, 0, 1, 1));
        let mut text_a = blank(size);
        let mut text_b = blank(size);
        let mut text_c = blank(size);
        text(&mut text_a, 0, 0, "A", false);
        text(&mut text_b, 0, 0, "B", false);
        text(&mut text_c, 0, 0, "C", false);
        let full = Rect {
            x: 0,
            y: 0,
            width: size.cols,
            height: size.rows,
        };
        let host = ColorProbe::default();
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        let render = |renderer: &mut Renderer,
                      terminal: &mut TerminalGuard,
                      chrome: &Frame,
                      later: &Frame,
                      text: &Frame|
         -> Vec<u8> {
            let scene = Scene {
                size,
                surfaces: vec![
                    Surface {
                        id: "text",
                        frame: text,
                        rect: full,
                        palette: None,
                        selection: &[],
                        search: &[],
                        focused: false,
                        faint: false,
                        content: SurfaceContent::Cells,
                    },
                    Surface {
                        id: "chrome",
                        frame: chrome,
                        rect: full,
                        palette: None,
                        selection: &[],
                        search: &[],
                        focused: false,
                        faint: false,
                        content: SurfaceContent::Graphics,
                    },
                    Surface {
                        id: "later",
                        frame: later,
                        rect: full,
                        palette: None,
                        selection: &[],
                        search: &[],
                        focused: false,
                        faint: false,
                        content: SurfaceContent::Graphics,
                    },
                ],
            };
            let mut out = Vec::new();
            renderer.render(&mut out, &scene, &host, terminal).unwrap();
            out
        };
        let first = render(&mut renderer, &mut terminal, &chrome, &later, &text_a);
        let first_text = String::from_utf8_lossy(&first);
        let later_id = first_text
            .split("\x1b_Ga=p,i=")
            .skip(1)
            .find_map(|chunk| {
                let (id, rest) = chunk.split_once(",p=")?;
                let (found, _) = rest.split_once(',')?;
                (found == "3").then(|| id.parse::<u32>().unwrap())
            })
            .unwrap_or_else(|| panic!("missing placement 3 in {first_text}"));
        let mut chrome_b = chrome.clone();
        chrome_b.placements.remove(1);
        let second = render(&mut renderer, &mut terminal, &chrome_b, &later, &text_b);
        let second_text = String::from_utf8_lossy(&second);
        assert!(!second_text.contains(&format!("\x1b_Ga=d,d=i,i={later_id}")));
        assert!(!second_text.contains(&format!("\x1b_Ga=p,i={later_id},")));
        let third = render(&mut renderer, &mut terminal, &chrome_b, &later, &text_c);
        let third_text = String::from_utf8_lossy(&third);
        assert!(!third_text.contains("\x1b_Ga="));
        let mut later_d = later.clone();
        later_d.placements.clear();
        let fourth = render(&mut renderer, &mut terminal, &chrome_b, &later_d, &text_c);
        let fourth_text = String::from_utf8_lossy(&fourth);
        assert!(fourth_text.contains(&format!(
            "\x1b_Ga=d,d=i,i={later_id},p=3,q=2\x1b\\"
        )));
        assert_eq!(terminal.graphics.projections.len(), 1);
    }

    #[test]
    fn disjoint_row_damage_does_not_rewrite_unchanged_middle_text() {
        let size = Size {
            cols: 40,
            rows: 2,
            cell_width: 8,
            cell_height: 16,
        };
        let host = ColorProbe::default();
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        let full = Rect {
            x: 0,
            y: 0,
            width: size.cols,
            height: size.rows,
        };
        let scene = |frame| Scene {
            size,
            surfaces: vec![Surface {
                id: "proof",
                rect: full,
                frame,
                palette: None,
                selection: &[],
                search: &[],
                focused: false,
                faint: false,
                content: SurfaceContent::Cells,
            }],
        };
        let mut before = blank(size);
        text(&mut before, 0, 0, "L", false);
        text(&mut before, 15, 0, "MIDDLE", false);
        text(&mut before, 35, 0, "R", false);
        let mut first = Vec::new();
        renderer
            .render(&mut first, &scene(&before), &host, &mut terminal)
            .unwrap();
        let mut after = before.clone();
        text(&mut after, 0, 0, "X", false);
        text(&mut after, 35, 0, "Y", false);
        let mut second = Vec::new();
        renderer
            .render(&mut second, &scene(&after), &host, &mut terminal)
            .unwrap();
        let output = String::from_utf8_lossy(&second);
        assert!(!output.contains("MIDDLE"));
        assert!(output.contains('X'));
        assert!(output.contains('Y'));
    }

    #[test]
    fn clipping_overflow_reports_resource_limit_before_output_and_plain_retry_succeeds() {
        let size = Size {
            cols: 10,
            rows: 4,
            cell_width: 8,
            cell_height: 16,
        };
        let full = Rect {
            x: 0,
            y: 0,
            width: size.cols,
            height: size.rows,
        };
        let image = Arc::new(Image {
            id: 1,
            generation: 1,
            width: 4,
            height: 4,
            format: PixelFormat::Rgba,
            pixels: vec![8; 4 * 4 * 4],
            source: None,
        });
        let placement = |id: u32| Placement {
            image_id: 1,
            generation: 1,
            placement_id: id,
            col: 0,
            row: 0,
            offset_x: 0,
            offset_y: 0,
            width: u32::from(size.cols) * size.cell_width,
            height: u32::from(size.rows) * size.cell_height,
            source_x: 0,
            source_y: 0,
            source_width: 4,
            source_height: 4,
            layer: ImageLayer::BelowText,
            z: -1,
        };
        let mut base = blank(size);
        base.images.push(Arc::clone(&image));
        base.placements.extend((1..=1020).map(placement));
        let mut optional = graphics_frame(size);
        optional.images.push(Arc::clone(&image));
        optional.placements.extend((2001..=2020).map(placement));
        let popup_rect = Rect {
            x: 2,
            y: 1,
            width: 6,
            height: 2,
        };
        let popup = blank(popup_rect.size(size));
        let surface = |id, frame, rect, content| Surface {
            id,
            frame,
            rect,
            palette: None,
            content,
            selection: &[],
            search: &[],
            focused: false,
            faint: false,
        };
        let host = ColorProbe::default();
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        let mut out = Vec::new();
        let overflowing = Scene {
            size,
            surfaces: vec![
                surface("base", &base, full, SurfaceContent::All),
                surface("optional", &optional, full, SurfaceContent::OptionalGraphics),
                surface("popup", &popup, popup_rect, SurfaceContent::Cells),
            ],
        };
        let error = renderer
            .render(&mut out, &overflowing, &host, &mut terminal)
            .unwrap_err();
        assert!(error.is::<SceneResourceLimit>(), "{error:?}");
        assert!(out.is_empty());

        let plain = Scene {
            size,
            surfaces: vec![
                surface("base", &base, full, SurfaceContent::All),
                surface("popup", &popup, popup_rect, SurfaceContent::Cells),
            ],
        };
        renderer
            .render(&mut out, &plain, &host, &mut terminal)
            .unwrap();
    }

    #[test]
    fn optional_graphics_yield_to_live_pixels_before_the_scene_limit() {
        let size = Size {
            cols: 62,
            rows: 2,
            cell_width: 8,
            cell_height: 16,
        };
        let base_rect = Rect {
            x: 0,
            y: 0,
            width: 5,
            height: 2,
        };
        let live_rect = Rect {
            x: 5,
            y: 0,
            width: 16,
            height: 2,
        };
        let source = (
            u32::from(live_rect.width) * size.cell_width,
            u32::from(live_rect.height) * size.cell_height,
        );
        let fit = crate::pixel_view::Fit::new(source, live_rect.size(size)).unwrap();
        let mut view = crate::pixel_view::View::new(fit);
        let baseline = crate::pixel_view::TileDamage::new(fit)
            .rasterize(
                &vec![255; (source.0 * source.1 * 4) as usize],
                PixelFormat::Rgba,
                1,
            )
            .unwrap()
            .expect("baseline pixels");
        view.apply(baseline, &mut Vec::new());
        let live_cost = view.retained_budget().1;
        let mut host = ColorProbe::default();
        let query = host.graphics.begin();
        let id = std::str::from_utf8(&query)
            .unwrap()
            .split("i=")
            .nth(1)
            .unwrap()
            .split(',')
            .next()
            .unwrap();
        host.feed(format!("graphics;Gi={id};OK").as_bytes());
        let live_surface = || view.surface("live", live_rect, size, &host).unwrap();
        let image = Arc::new(Image {
            id: 1,
            generation: 1,
            width: 1,
            height: 1,
            format: PixelFormat::Rgba,
            pixels: vec![8, 24, 48, 255],
            source: None,
        });
        let mut base = blank(base_rect.size(size));
        base.images.push(Arc::clone(&image));
        let count = geometry::MAX_PLACEMENTS - live_cost;
        base.placements.extend((1..=count as u32).map(|id| Placement {
            image_id: 1,
            generation: 1,
            placement_id: id,
            col: 0,
            row: 0,
            offset_x: 0,
            offset_y: 0,
            width: 1,
            height: 1,
            source_x: 0,
            source_y: 0,
            source_width: 1,
            source_height: 1,
            layer: ImageLayer::BelowText,
            z: -1,
        }));
        let mut optional = graphics_frame(size);
        optional.images.push(Arc::clone(&image));
        optional.placements.extend((3001..=3002).map(|id| Placement {
            image_id: 1,
            generation: 1,
            placement_id: id,
            col: 0,
            row: 0,
            offset_x: 0,
            offset_y: 0,
            width: 1,
            height: 1,
            source_x: 0,
            source_y: 0,
            source_width: 1,
            source_height: 1,
            layer: ImageLayer::BelowText,
            z: -1,
        }));
        let full = Rect {
            x: 0,
            y: 0,
            width: size.cols,
            height: size.rows,
        };
        let surface = |id, frame, rect, content| Surface {
            id,
            frame,
            rect,
            palette: None,
            content,
            selection: &[],
            search: &[],
            focused: false,
            faint: false,
        };
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        let mut out = Vec::new();
        let blocked = Scene {
            size,
            surfaces: vec![
                surface("base", &base, base_rect, SurfaceContent::All),
                live_surface(),
                surface("optional", &optional, full, SurfaceContent::OptionalGraphics),
            ],
        };
        let error = renderer
            .render(&mut out, &blocked, &host, &mut terminal)
            .unwrap_err();
        assert!(error.is::<SceneResourceLimit>(), "{error:?}");
        assert!(out.is_empty());
        let plain = Scene {
            size,
            surfaces: vec![
                surface("base", &base, base_rect, SurfaceContent::All),
                live_surface(),
            ],
        };
        renderer
            .render(&mut out, &plain, &host, &mut terminal)
            .unwrap();
        assert!(renderer.pixel_view_presented(1));
    }

    #[test]
    fn adaptive_damage_preserves_both_stock_fit_siblings_until_compaction() {
        use crate::pixel_view::{Fit, TileDamage, View};
        let size = Size {
            cols: 68,
            rows: 8,
            cell_width: 8,
            cell_height: 16,
        };
        let rect = |x, width| Rect {
            x,
            y: 0,
            width,
            height: 8,
        };
        let filler = rect(0, 4);
        let left = rect(4, 32);
        let right = rect(36, 32);
        let fit = Fit::new((256, 128), left.size(size)).unwrap();
        let mut host = ColorProbe::default();
        let query = host.graphics.begin();
        let id = std::str::from_utf8(&query)
            .unwrap()
            .split("i=")
            .nth(1)
            .unwrap()
            .split(',')
            .next()
            .unwrap();
        host.feed(format!("graphics;Gi={id};OK").as_bytes());
        let overlay = graphics_frame(size);
        for (images, placements, divider) in [
            (geometry::MAX_IMAGES - 4, geometry::MAX_IMAGES - 4, false),
            (1, geometry::MAX_PLACEMENTS - 5, true),
        ] {
            let mut ordinary = graphics_frame(filler.size(size));
            ordinary.images.extend((1..=images as u32).map(|id| {
                Arc::new(Image {
                    id,
                    generation: 1,
                    width: 1,
                    height: 1,
                    format: PixelFormat::Rgba,
                    pixels: vec![8, 24, 48, 255],
                    source: None,
                })
            }));
            ordinary
                .placements
                .extend((0..placements).map(|index| Placement {
                    image_id: (index % images + 1) as u32,
                    generation: 1,
                    placement_id: index as u32 + 1,
                    col: i32::from(index == placements - 1),
                    row: 0,
                    offset_x: 0,
                    offset_y: 0,
                    width: 1,
                    height: 1,
                    source_x: 0,
                    source_y: 0,
                    source_width: 1,
                    source_height: 1,
                    layer: ImageLayer::BelowText,
                    z: -1,
                }));
            let mut a = View::new(fit);
            let mut b = View::new(fit);
            let mut a_damage = TileDamage::new(fit);
            let mut b_damage = TileDamage::new(fit);
            let mut pixels = vec![255; 256 * 128 * 4];
            let apply = |view: &mut View, damage: &mut TileDamage, pixels: &[u8], generation| {
                view.apply(
                    damage
                        .rasterize(pixels, PixelFormat::Rgba, generation)
                        .unwrap()
                        .unwrap(),
                    &mut Vec::new(),
                );
            };
            apply(&mut a, &mut a_damage, &pixels, 1);
            apply(&mut b, &mut b_damage, &pixels, 2);

            let mut renderer = Renderer::default();
            let mut terminal = terminal();
            let mut draw = |a: &View, b: &View, cover: bool, release: bool| {
                let surface = |id, frame, rect, content| Surface {
                    id,
                    frame,
                    rect,
                    content,
                    palette: None,
                    selection: &[],
                    search: &[],
                    focused: false,
                    faint: false,
                };
                let mut surfaces = vec![
                    surface("ordinary", &ordinary, filler, SurfaceContent::All),
                    a.surface("left", left, size, &host).unwrap(),
                    b.surface("right", right, size, &host).unwrap(),
                ];
                if cover {
                    surfaces.push(surface(
                        "divider",
                        &overlay,
                        rect(left.x + 3, 1),
                        SurfaceContent::Cells,
                    ));
                }
                if release {
                    surfaces.push(surface(
                        "release",
                        &overlay,
                        rect(1, 1),
                        SurfaceContent::Cells,
                    ));
                }
                let scene = Scene { size, surfaces };
                let mut out = Vec::new();
                renderer
                    .render(&mut out, &scene, &host, &mut terminal)
                    .unwrap();
                let hits = renderer.hit_map(&scene);
                assert_eq!(hits.hit_test(left.x, 0), Some("left"));
                assert_eq!(hits.hit_test(right.x, 0), Some("right"));
                assert_eq!(
                    hits.hit_test(left.x + 3, 0),
                    Some(if cover { "divider" } else { "left" })
                );
                out
            };
            draw(&a, &b, false, false);
            pixels[..256 * 16 * 4].fill(42);
            a_damage.damage(0..256, 0..16);
            b_damage.damage(0..256, 0..16);
            apply(&mut a, &mut a_damage, &pixels, 3);
            apply(&mut b, &mut b_damage, &pixels, 4);
            let out = draw(&a, &b, divider, false);
            assert!(!String::from_utf8_lossy(&out).contains("Limit"));
            assert!(a.needs_fixed_tiles() && b.needs_fixed_tiles());

            a_damage.set_fixed(true);
            let (format, compact) = a.complete_crops().unwrap().packed();
            assert_eq!(format, PixelFormat::Rgba);
            assert_eq!(compact, pixels);
            apply(&mut a, &mut a_damage, &compact, 5);
            draw(&a, &b, divider, false);
            assert!(b.needs_fixed_tiles());
            b_damage.set_fixed(true);
            apply(&mut b, &mut b_damage, &pixels, 6);
            draw(&a, &b, divider, false);
            assert!(a.needs_fixed_tiles() && b.needs_fixed_tiles());
            draw(&a, &b, divider, true);
            assert!(!a.needs_fixed_tiles() && !b.needs_fixed_tiles());
        }
    }

    fn canonical_style(style: &Style, frame: &Frame) -> Style {
        effective_style(
            style,
            frame,
            PaletteOverride {
                foreground: None,
                background: None,
                palette: &[],
                preserve_ansi: 0,
            },
            &NativeColors {
                foreground: false,
                background: false,
                palette: [false; 16],
            },
            None,
        )
    }

    #[test]
    fn blank_annotation_ink_uses_only_confirmed_normal_colors_and_preserves_other_ink() {
        let size = Size { cols: 3, rows: 1, cell_width: 8, cell_height: 16 };
        let bounds = Rect { x: 0, y: 0, width: 3, height: 1 };
        let light = [240, 240, 240];
        let dark = [20, 20, 20];
        let accent = [140, 90, 210];
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        for normal in [[light, dark], [dark, light]] {
            for (paper, weak, expected) in [
                ([24, 28, 32], [101, 123, 131], light),
                ([244, 240, 224], [199, 199, 199], dark),
            ] {
                for inverse in [false, true] {
                    let mut pane = blank(size);
                    text(&mut pane, 0, 0, " G ", false);
                    for cell in &mut pane.rows[0].cells {
                        cell.style.foreground_source = ColorSource::Rgb(if inverse { paper } else { weak });
                        cell.style.background_source = ColorSource::Rgb(if inverse { weak } else { paper });
                        cell.style.inverse = inverse;
                    }
                    let mut annotation = blank(size);
                    annotation.foreground = normal[0];
                    annotation.background = normal[1];
                    text(&mut annotation, 0, 0, "LAS", false);
                    annotation.rows[0].cells[2].style.foreground_source = ColorSource::Rgb(accent);
                    let scene = Scene {
                        size,
                        surfaces: vec![
                            Surface {
                                id: "pane", rect: bounds, frame: &pane,
                                palette: None, content: SurfaceContent::All, selection: &[],
                                search: &[], focused: true, faint: false,
                            },
                            Surface {
                                id: "annotation", rect: bounds, frame: &annotation,
                                palette: None, content: SurfaceContent::Annotation(bounds), selection: &[],
                                search: &[], focused: false, faint: false,
                            },
                        ],
                    };
                    for evidence in 0..3 {
                        let mut host = ColorProbe {
                            truecolor: evidence != 0,
                            ..Default::default()
                        };
                        if evidence != 1 {
                            host.foreground = Some(normal[0]);
                            host.background = Some(normal[1]);
                        }
                        renderer.render(&mut Vec::new(), &scene, &host, &mut terminal).unwrap();
                        let cells = &renderer.canvas.as_ref().unwrap().rows[0].cells;
                        let visible = |style: &Style| if style.inverse {
                            (style.background, style.foreground)
                        } else {
                            (style.foreground, style.background)
                        };
                        assert_eq!(visible(&cells[0].style), (if evidence == 2 { expected } else { weak }, paper));
                        assert_eq!(visible(&cells[1].style), (weak, paper));
                        assert_eq!(visible(&cells[2].style), (accent, paper));
                    }
                }
            }
        }
    }

    #[test]
    fn an_image_under_a_popup_edge_keeps_the_outline() {
        let size = Size { cols: 12, rows: 5, cell_width: 8, cell_height: 16 };
        let card = Rect { x: 2, y: 1, width: 7, height: 3 };
        let fill = ColorSource::Rgb([120; 3]);
        let mut pane = blank(size);
        let mut popup = crate::UiSurface::new(card.size(size));
        popup.paint(card.size(size), crate::window::PopupRim::Outline.rows(card.size(size), ""), None);
        popup.frame.background = [120; 3];
        pane.images.push(Arc::new(Image {
            id: 1, generation: 1, width: 8, height: 16, format: PixelFormat::Rgba,
            pixels: vec![255; 8 * 16 * 4], source: None,
        }));
        pane.placements.push(Placement {
            image_id: 1, generation: 1, placement_id: 1, col: 4, row: 1, offset_x: 0, offset_y: 0,
            width: 8, height: 16, source_x: 0, source_y: 0, source_width: 8, source_height: 16,
            layer: ImageLayer::AboveText, z: 0,
        });
        let host = ColorProbe { truecolor: true, background: Some(pane.background), ..Default::default() };
        let mut renderer = Renderer::default();
        let scene = Scene { size, surfaces: vec![
            Surface { id: "pane", rect: Rect { x: 0, y: 0, width: 12, height: 5 }, frame: &pane, palette: None,
                content: SurfaceContent::All, selection: &[], search: &[], focused: true, faint: false },
            Surface { id: "popup", rect: card, frame: &popup.frame, palette: None,
                content: SurfaceContent::AdaptivePopup { fill, attachment: None },
                selection: &[], search: &[], focused: false, faint: false },
        ] };
        renderer.render(&mut Vec::new(), &scene, &host, &mut terminal()).unwrap();
        assert_eq!(renderer.canvas.as_ref().unwrap().rows[1].cells[2].text, "╭");
    }

    #[test]
    fn stationary_popup_regains_its_outline_when_one_visible_neighbor_changes() {
        let size = Size { cols: 12, rows: 5, cell_width: 8, cell_height: 16 };
        let area = Rect { x: 0, y: 0, width: 12, height: 5 };
        let card = Rect { x: 2, y: 1, width: 7, height: 3 };
        let fill = ColorSource::Rgb([120; 3]);
        let mut pane = blank(size);
        let mut popup = crate::UiSurface::new(card.size(size));
        popup.paint(card.size(size), crate::window::PopupRim::Outline.rows(card.size(size), ""), None);
        popup.frame.background = [120; 3];
        // Wide glyphs cross both sides of the card in the revealed rows.
        text(&mut pane, 0, 1, "a界b界cd界ef", false);
        text(&mut pane, 0, 3, "more content", false);
        pane.cursor.visible = true;
        pane.cursor.x = 4;
        pane.cursor.y = 1;
        let mut overlays = crate::overlay::OverlayStack::<()>::default();
        let host = ColorProbe { truecolor: true, background: Some(pane.background), ..Default::default() };
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        for (inverse, top, bottom) in [
            (false, "a界b界cd界ef", "more content"),
            (true, "a ╭─────╮ ef", "mo╰─────╯ent"),
            (false, "a界b界cd界ef", "more content"),
        ] {
            let neighbor = &mut pane.rows[2].cells[9].style;
            neighbor.foreground_source = fill;
            neighbor.inverse = inverse;
            let scene = Scene { size, surfaces: vec![
                Surface { id: "pane", rect: area, frame: &pane, palette: None, content: SurfaceContent::All,
                    selection: &[], search: &[], focused: true, faint: false },
                Surface { id: "popup", rect: card, frame: &popup.frame, palette: None,
                    content: SurfaceContent::AdaptivePopup { fill, attachment: None },
                    selection: &[], search: &[], focused: false, faint: false },
            ] };
            renderer.render(&mut Vec::new(), &scene, &host, &mut terminal).unwrap();
            let rows = &renderer.canvas.as_ref().unwrap().rows;
            let line = |row: usize| rows[row].cells.iter().map(|cell| cell.text.as_str()).collect::<String>();
            assert_eq!(line(1), top);
            assert_eq!(line(3), bottom);
            // Pointer input follows the cells: what shows the pane belongs to it.
            overlays.present("popup", crate::overlay::Placement::framed(card, size), crate::overlay::Policy::PASSIVE, None);
            let hits = renderer.hit_map(&scene);
            assert!(renderer.hits_changed());
            overlays.presented(&hits);
            for y in [1, 2, 3] {
                let popup = inverse || y == 2;
                assert_eq!(hits.hit_test(4, y), Some(if popup { "popup" } else { "pane" }), "row {y}");
                assert_eq!(
                    overlays.route_pointer(4, y, PointerPhase::Wheel, MouseButton::WheelDown),
                    if popup {
                        PointerRoute::Target { id: "popup", content: y == 2 }
                    } else {
                        PointerRoute::Pass
                    },
                    "row {y}"
                );
            }
            assert_eq!(renderer.canvas.as_ref().unwrap().cursor.visible, !inverse);
            // The sides keep the fill, so the text never touches the pane.
            assert_eq!(rows[2].cells[2].text, if inverse { "│" } else { " " });
            assert_eq!(rows[2].cells[2].style.background, [120; 3]);
        }
    }

    #[test]
    fn annotation_defaults_follow_mixed_underlays_and_preserve_explicit_colors() {
        let size = Size { cols: 5, rows: 1, cell_width: 8, cell_height: 16 };
        let bounds = Rect { x: 0, y: 0, width: 5, height: 1 };
        let clip = Rect { x: 1, y: 0, width: 3, height: 1 };
        let accent = [180, 90, 230];
        let explicit_background = [40, 70, 100];
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        for (foreground, background) in [
            ([230, 235, 240], [20, 25, 30]),
            ([20, 25, 30], [230, 235, 240]),
        ] {
            for inverse in [false, true] {
                let mut pane = blank(size);
                text(&mut pane, 0, 0, "abcde", false);
                for cell in &mut pane.rows[0].cells {
                    cell.style.foreground_source = ColorSource::Rgb(foreground);
                    cell.style.background_source = ColorSource::Rgb(background);
                    cell.style.inverse = inverse;
                }
                let mut annotation = blank(size);
                annotation.foreground = background;
                annotation.background = foreground;
                text(&mut annotation, 1, 0, "SLX", false);
                annotation.rows[0].cells[1].style.foreground_source = ColorSource::Rgb(accent);
                annotation.rows[0].cells[3].style.background_source =
                    ColorSource::Rgb(explicit_background);
                let scene = Scene {
                    size,
                    surfaces: vec![
                        Surface {
                            id: "pane", rect: bounds, frame: &pane,
                            palette: None, content: SurfaceContent::All, selection: &[],
                            search: &[], focused: true, faint: false,
                        },
                        Surface {
                            id: "annotation", rect: bounds, frame: &annotation,
                            palette: None, content: SurfaceContent::Annotation(clip), selection: &[],
                            search: &[], focused: false, faint: false,
                        },
                    ],
                };
                renderer.render(&mut Vec::new(), &scene, &ColorProbe::default(), &mut terminal).unwrap();
                let cells = &renderer.canvas.as_ref().unwrap().rows[0].cells;
                let visible = |style: &Style| if style.inverse {
                    (style.background, style.foreground)
                } else {
                    (style.foreground, style.background)
                };
                let (ink, paper) = if inverse {
                    (background, foreground)
                } else {
                    (foreground, background)
                };
                assert_eq!(visible(&cells[1].style), (accent, paper));
                assert_eq!(visible(&cells[2].style), (ink, paper));
                assert_eq!(visible(&cells[3].style), (ink, explicit_background));
                assert_eq!(cells.iter().map(|cell| cell.text.as_str()).collect::<String>(), "aSLXe");
            }
        }
    }

    #[test]
    fn tight_annotations_paint_without_owning_hits_focus_or_cursor_occlusion() {
        let size = Size { cols: 4, rows: 1, cell_width: 8, cell_height: 16 };
        let mut pane = blank(size);
        text(&mut pane, 0, 0, "abcd", false);
        pane.cursor.visible = true;
        pane.cursor.x = 1;
        let mut annotation = blank(size);
        text(&mut annotation, 1, 0, "L", false);
        annotation.cursor.visible = true;
        annotation.cursor.x = 3;
        let bounds = Rect { x: 0, y: 0, width: 4, height: 1 };
        let clip = Rect { x: 1, y: 0, width: 1, height: 1 };
        let mut scene = Scene {
            size,
            surfaces: vec![
                Surface {
                    id: "pane", rect: bounds, frame: &pane,
                    palette: None, content: SurfaceContent::All, selection: &[],
                    search: &[], focused: true, faint: false,
                },
                Surface {
                    id: "annotation", rect: bounds, frame: &annotation,
                    palette: None, content: SurfaceContent::Annotation(clip), selection: &[],
                    search: &[], focused: true, faint: false,
                },
            ],
        };
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        renderer.render(&mut Vec::new(), &scene, &ColorProbe::default(), &mut terminal).unwrap();
        let canvas = renderer.canvas.as_ref().unwrap();
        assert_eq!(canvas.rows[0].cells.iter().map(|cell| cell.text.as_str()).collect::<String>(), "aLcd");
        assert!(canvas.cursor.visible);
        assert_eq!((canvas.cursor.x, canvas.cursor.y), (1, 0));
        for x in 0..4 {
            assert_eq!(scene.hit_test(x, 0), Some("pane"));
            assert_eq!(scene.hit_map().hit_test(x, 0), Some("pane"));
        }
        scene.surfaces[1].focused = false;
        scene.surfaces[1].content = SurfaceContent::CellsClipped(clip);
        renderer.render(&mut Vec::new(), &scene, &ColorProbe::default(), &mut terminal).unwrap();
        assert!(!renderer.canvas.as_ref().unwrap().cursor.visible);
        assert_eq!(scene.hit_test(1, 0), Some("annotation"));
        scene.surfaces.pop();
        renderer.render(&mut Vec::new(), &scene, &ColorProbe::default(), &mut terminal).unwrap();
        let canvas = renderer.canvas.as_ref().unwrap();
        assert_eq!(canvas.rows[0].cells[1].text, "b");
        assert!(canvas.cursor.visible);
    }

    #[test]
    fn below_background_images_keep_default_pane_cells_native_under_view_palettes() {
        let size = Size { cols: 2, rows: 1, cell_width: 8, cell_height: 16 };
        let theme = [30, 30, 46];
        let explicit = [200, 10, 10];
        let mut pane = blank(size);
        pane.rows[0].cells[1].style.background_source = ColorSource::Rgb(explicit);
        pane.rows[0].cells[1].style.background = explicit;
        let image = Arc::new(Image {
            id: 4, generation: 1, width: 16, height: 16,
            format: PixelFormat::Rgba, pixels: vec![255; 16 * 16 * 4],
            source: None,
        });
        pane.images.push(Arc::clone(&image));
        pane.placements.push(Placement {
            image_id: image.id, generation: image.generation, placement_id: 1,
            col: 0, row: 0, offset_x: 0, offset_y: 0,
            width: 16, height: 16, source_x: 0, source_y: 0,
            source_width: 16, source_height: 16,
            layer: ImageLayer::BelowBackground, z: i32::MIN,
        });
        let host = ColorProbe {
            truecolor: true,
            background: Some([0, 0, 0]),
            foreground: Some([255, 255, 255]),
            ..ColorProbe::default()
        };
        let render = |frame: &Frame| {
            let scene = Scene {
                size,
                surfaces: vec![Surface {
                    id: "pane", rect: Rect { x: 0, y: 0, width: 2, height: 1 }, frame,
                    palette: Some(PaletteOverride { foreground: Some([205, 214, 244]), background: Some(theme), palette: &[], preserve_ansi: 0 }),
                    content: SurfaceContent::All, selection: &[], search: &[],
                    focused: false, faint: false,
                }],
            };
            let mut renderer = Renderer::default();
            let mut terminal = terminal();
            let mut out = Vec::new();
            renderer.render(&mut out, &scene, &host, &mut terminal).unwrap();
            let cells = renderer.canvas.as_ref().unwrap().rows[0].cells.clone();
            (cells, String::from_utf8_lossy(&out).into_owned())
        };

        let (cells, out) = render(&pane);
        assert_eq!(cells[0].style.background_source, ColorSource::Default);
        assert_eq!(cells[1].style.background_source, ColorSource::Rgb(explicit));
        assert!(out.contains("\x1b[49m"), "{out:?}");
        assert!(!out.contains("48;2;30;30;46"), "{out:?}");

        pane.placements[0].layer = ImageLayer::BelowText;
        pane.placements[0].z = -1;
        let (cells, out) = render(&pane);
        assert_eq!(cells[0].style.background_source, ColorSource::Rgb(theme));
        assert!(out.contains("48;2;30;30;46"), "{out:?}");
    }

    #[test]
    fn borrowed_palettes_recolor_independent_views_and_removal_restores_canonical_colors() {
        let size = Size {
            cols: 15,
            rows: 2,
            cell_width: 8,
            cell_height: 16,
        };
        let mut source = blank(Size {
            cols: 5,
            rows: 1,
            ..size
        });
        source.foreground = [201, 202, 203];
        source.background = [21, 22, 23];
        source.palette = vec![[60, 70, 80]; 17];
        source.palette[1] = [101, 102, 103];
        source.palette[2] = [111, 112, 113];
        source.palette[3] = [121, 122, 123];
        source.palette[16] = [131, 132, 133];
        text(&mut source, 0, 0, "DAREF", false);
        for cell in &mut source.rows[0].cells {
            cell.style.foreground_source = ColorSource::Default;
            cell.style.background_source = ColorSource::Default;
            cell.style.underline_source = ColorSource::Default;
            cell.style.underline = 1;
        }
        let ansi = &mut source.rows[0].cells[1].style;
        ansi.foreground_source = ColorSource::Palette(1);
        ansi.background_source = ColorSource::Palette(2);
        ansi.underline_source = ColorSource::Palette(3);
        let literal = &mut source.rows[0].cells[2].style;
        literal.foreground_source = ColorSource::Rgb([141, 142, 143]);
        literal.background_source = ColorSource::Rgb([151, 152, 153]);
        literal.underline_source = ColorSource::Rgb([161, 162, 163]);
        let extended = &mut source.rows[0].cells[3].style;
        extended.foreground_source = ColorSource::Palette(16);
        extended.background_source = ColorSource::Palette(16);
        extended.underline_source = ColorSource::Palette(16);
        source.rows[0].cells[4].style.foreground_source = ColorSource::Palette(1);
        let rows = source.rows.clone();
        let cells = source.rows[0].cells.as_ptr();
        let canonical_palette = source.palette.clone();
        let mut first = [[10, 20, 30]; 16];
        first[1] = [31, 32, 33];
        first[2] = [41, 42, 43];
        first[3] = [51, 52, 53];
        let mut second = [[90, 100, 110]; 16];
        second[1] = [61, 62, 63];
        second[2] = [71, 72, 73];
        second[3] = [81, 82, 83];
        let palettes = [
            Some(PaletteOverride {
                foreground: Some([11, 12, 13]),
                background: Some([14, 15, 16]),
                palette: &first,
                preserve_ansi: 0,
            }),
            Some(PaletteOverride {
                foreground: Some([17, 18, 19]),
                background: None,
                palette: &second,
                preserve_ansi: 1 << 1,
            }),
            None,
        ];
        let mut scene = Scene {
            size,
            surfaces: palettes
                .into_iter()
                .enumerate()
                .map(|(index, palette)| Surface { id: ["first", "second", "canonical"][index],
                rect: Rect {
                    x: index as u16 * 5,
                    y: 0,
                    width: 5,
                    height: 1,
                },
                frame: &source,
                palette,
                content: SurfaceContent::Cells,
                selection: &[],
                search: &[],
                focused: false,
                faint: false, })
                .collect(),
        };
        let mut host = ColorProbe {
            truecolor: true,
            foreground: None,
            background: None,
            ..ColorProbe::default()
        };
        for (index, rgb) in source.palette.iter().take(16).enumerate() {
            host.palette.insert(index, *rgb);
        }
        let mut physical_palette = [[60, 70, 80]; 256];
        physical_palette[..source.palette.len()].copy_from_slice(&source.palette);
        let mut physical = bkpr_terminal_engine::Terminal::new(size).unwrap();
        physical
            .set_theme_colors(
                Some(source.foreground), Some(source.background), None,
                Some(&physical_palette), |_| Ok::<_, bkpr_terminal_engine::Error>(()),
            )
            .unwrap();
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        let mut bytes = Vec::new();
        renderer
            .render(&mut bytes, &scene, &host, &mut terminal)
            .unwrap();
        physical.feed(&bytes).unwrap();
        let observed = physical.snapshot().unwrap();
        for (index, (foreground, background, palette)) in [
            ([11, 12, 13], [14, 15, 16], first.as_slice()),
            ([17, 18, 19], source.background, second.as_slice()),
            (
                source.foreground,
                source.background,
                source.palette.as_slice(),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let view = &observed.rows[0].cells[index * 5..index * 5 + 5];
            let red = if index == 1 { source.palette[1] } else { palette[1] };
            let expected = [
                (foreground, background, foreground),
                (red, palette[2], palette[3]),
                ([141, 142, 143], [151, 152, 153], [161, 162, 163]),
                ([131, 132, 133], [131, 132, 133], [131, 132, 133]),
                (red, background, red),
            ];
            for (cell, (fg, bg, underline)) in view.iter().zip(expected) {
                assert_eq!(cell.style.foreground, fg, "view {index}: {}", cell.text);
                assert_eq!(cell.style.background, bg, "view {index}: {}", cell.text);
                assert_eq!(
                    cell.style.underline_color, underline,
                    "view {index}: {}",
                    cell.text
                );
                assert_eq!(cell.style.underline, 1);
            }
        }
        for surface in &mut scene.surfaces {
            surface.palette = None;
        }
        bytes.clear();
        renderer
            .render(&mut bytes, &scene, &host, &mut terminal)
            .unwrap();
        physical.feed(&bytes).unwrap();
        let restored = physical.snapshot().unwrap();
        for index in 0..3 {
            assert_eq!(
                &restored.rows[0].cells[index * 5..index * 5 + 5],
                &observed.rows[0].cells[10..15],
            );
        }
        assert_eq!(source.rows, rows);
        assert_eq!(source.rows[0].cells.as_ptr(), cells);
        assert_eq!(source.palette, canonical_palette);
        assert_eq!(source.foreground, [201, 202, 203]);
        assert_eq!(source.background, [21, 22, 23]);
    }

    #[test]
    fn borrowed_palette_preserves_annotations_clipping_and_focused_cursor() {
        let size = Size {
            cols: 6,
            rows: 3,
            cell_width: 8,
            cell_height: 16,
        };
        let mut source = blank(Size {
            cols: 4,
            rows: 1,
            ..size
        });
        text(&mut source, 0, 0, "ABCD", false);
        source.cursor.x = 2;
        source.cursor.y = 0;
        source.cursor.visible = false;
        for cell in &mut source.rows[0].cells {
            cell.style.foreground_source = ColorSource::Palette(1);
            cell.style.background_source = ColorSource::Default;
            cell.style.underline_source = ColorSource::Default;
            cell.style.bold = true;
        }
        source.rows[0].cells[1].style.inverse = true;
        let palette = [[31, 32, 33]; 16];
        let selection = [SelectionSpan {
            row: 0,
            start: 1,
            end: 2,
        }];
        let search = [SearchSpan {
            row: 0,
            start: 2,
            end: 3,
            selected: true,
        }];
        let scene = Scene {
            size,
            surfaces: vec![Surface {
                id: "clipped",
                rect: Rect {
                    x: 1,
                    y: 1,
                    width: 4,
                    height: 1,
                },
                frame: &source,
                palette: Some(PaletteOverride {
                    foreground: Some([11, 12, 13]),
                    background: Some([21, 22, 23]),
                    palette: &palette,
                    preserve_ansi: 0,
                }),
                content: SurfaceContent::CellsClipped(Rect {
                    x: 1,
                    y: 0,
                    width: 2,
                    height: 1,
                }),
                selection: &selection,
                search: &search,
                focused: true,
                faint: true,
            }],
        };
        let host = ColorProbe {
            truecolor: true,
            ..ColorProbe::default()
        };
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        let mut bytes = Vec::new();
        renderer
            .render(&mut bytes, &scene, &host, &mut terminal)
            .unwrap();
        let mut physical = bkpr_terminal_engine::Terminal::new(size).unwrap();
        physical.feed(&bytes).unwrap();
        let observed = physical.snapshot().unwrap();
        assert_eq!(observed.rows[1].cells[1].text.trim(), "");
        assert_eq!(observed.rows[1].cells[2].text, "B");
        assert_eq!(observed.rows[1].cells[3].text, "C");
        assert_eq!(observed.rows[1].cells[4].text.trim(), "");
        let selected = &observed.rows[1].cells[2].style;
        assert!(
            !selected.inverse,
            "selection toggles the original inverse intent"
        );
        assert!(selected.bold && selected.faint);
        assert_eq!(selected.foreground, [31, 32, 33]);
        assert_eq!(selected.background, [21, 22, 23]);
        let searched = &observed.rows[1].cells[3].style;
        assert!(searched.inverse && searched.bold && searched.faint);
        assert_eq!(searched.underline, 1);
        let cursor = &renderer.canvas.as_ref().unwrap().cursor;
        assert_eq!((cursor.x, cursor.y, cursor.visible), (3, 1, false));
        assert!(source.rows[0].cells[1].style.inverse);
        assert!(!source.rows[0].cells[2].style.inverse);
        assert!(!source.rows[0].cells[2].style.faint);
        assert_eq!(source.rows[0].cells[2].style.underline, 0);
    }
    #[test]
    fn hit_testing_uses_topmost_geometry() {
        let size = Size {
            cols: 20,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        };
        let frame = blank(size);
        let scene = Scene {
            size,
            surfaces: vec![
                Surface {
                    id: "pane",
                    rect: Rect {
                        x: 0,
                        y: 0,
                        width: 20,
                        height: 10,
                    },
                    frame: &frame,
                    palette: None,
                    selection: &[],
                    search: &[],
                    focused: true,
                    faint: false,
                    content: SurfaceContent::All,
                },
                Surface {
                    id: "popup",
                    rect: Rect {
                        x: 4,
                        y: 2,
                        width: 8,
                        height: 4,
                    },
                    frame: &frame,
                    palette: None,
                    selection: &[],
                    search: &[],
                    focused: false,
                    faint: false,
                    content: SurfaceContent::All,
                },
            ],
        };
        assert_eq!(scene.hit_test(5, 3), Some("popup"));
        assert_eq!(scene.hit_test(0, 0), Some("pane"));
        assert_eq!(scene.hit_test(20, 0), None);
    }
    #[test]
    fn trusted_text_clips_wide_cells() {
        let mut f = blank(Size {
            cols: 3,
            rows: 1,
            cell_width: 8,
            cell_height: 16,
        });
        text(&mut f, 0, 0, "界x界", false);
        assert_eq!(f.rows[0].cells[0].width, 2);
        assert_eq!(f.rows[0].cells[1].width, 0);
        assert_eq!(f.rows[0].cells[2].text, "x");
    }
    #[test]
    fn ui_text_uses_whole_graphemes_and_repairs_intersected_glyphs() {
        for (glyph, width) in [
            ("👩‍💻", 2),
            ("✈\u{fe0f}", 2),
            ("🇫🇷", 2),
            ("e\u{301}", 1),
            ("界", 2),
        ] {
            assert_eq!(crate::text_width(glyph), width);
            let mut frame = blank(Size {
                cols: 5,
                rows: 1,
                cell_width: 8,
                cell_height: 16,
            });
            text(&mut frame, 1, 0, glyph, true);
            let cells = &frame.rows[0].cells;
            assert_eq!(cells[1].text, glyph);
            assert_eq!(usize::from(cells[1].width), width);
            assert!(cells[1..1 + width].iter().all(|cell| cell.style.inverse));
            if width == 2 {
                assert_eq!(cells[2].width, 0);
                assert!(cells[2].text.is_empty());
                text(&mut frame, 2, 0, "x", false);
                assert_eq!(frame.rows[0].cells[1].text, " ");
                assert_eq!(frame.rows[0].cells[1].width, 1);
                assert!(!frame.rows[0].cells[1].style.inverse);
            }
            let before = frame.clone();
            text(&mut frame, 4, 0, glyph, false);
            if width == 2 {
                assert_eq!(frame, before);
            } else {
                assert_eq!(frame.rows[0].cells[4].text, glyph);
            }
        }
        let mut frame = blank(Size {
            cols: 3,
            rows: 1,
            cell_width: 8,
            cell_height: 16,
        });
        text(&mut frame, 0, 0, "\u{301}👩\x1b\u{200d}\u{10eeee}💻!", false);
        assert_eq!(frame.rows[0].cells[0].text, "👩‍💻");
        assert_eq!(frame.rows[0].cells[0].width, 2);
        assert_eq!(frame.rows[0].cells[2].text, "!");
    }

    #[test]
    fn unsupported_ui_glyph_keeps_its_extent_without_invalid_cells_or_source_mutation() {
        // unicode-width assigns this scalar three columns; canonical cells
        // cannot represent a single glyph wider than two.
        let value = String::from("\u{17d8}");
        assert_eq!(crate::text_width(&value), 3);
        let mut frame = blank(Size {
            cols: 5,
            rows: 1,
            cell_width: 8,
            cell_height: 16,
        });
        text(&mut frame, 3, 0, "!N", false);
        text(&mut frame, 0, 0, &value, true);
        assert_eq!(value, "\u{17d8}");
        assert_eq!(frame.rows[0].cells[0].text, "\u{fffd}");
        assert!(frame.rows[0].cells[..3].iter().all(|cell| cell.width == 1 && cell.style.inverse));
        assert_eq!(frame.rows[0].cells[1].text, " ");
        assert_eq!(frame.rows[0].cells[2].text, " ");
        assert_eq!(frame.rows[0].cells[3].text, "!");
        assert_eq!(frame.rows[0].cells[4].text, "N");
        let before = frame.clone();
        text(&mut frame, 3, 0, &value, false);
        assert_eq!(frame, before);
        let mut graphics = GraphicsState::new(1000);
        let mut bytes = Vec::new();
        draw(&mut bytes, &frame, frame.size, "", &ColorProbe::default(), &mut graphics).unwrap();
        let mut physical = bkpr_terminal_engine::Terminal::new(frame.size).unwrap();
        physical.feed(&bytes).unwrap();
        let observed = physical.snapshot().unwrap();
        assert_eq!(observed.rows[0].cells[0].text, "\u{fffd}");
        assert_eq!(observed.rows[0].cells[3].text, "!");
        assert_eq!(observed.rows[0].cells[4].text, "N");
    }

    #[test]
    fn oversized_grapheme_retains_equal_extent_representable_scalars() {
        let value = String::from("क\u{94d}क\u{94d}क");
        assert_eq!(crate::text_width(&value), 3);
        let mut frame = blank(Size {
            cols: 5,
            rows: 1,
            cell_width: 8,
            cell_height: 16,
        });
        text(&mut frame, 3, 0, "!N", false);
        text(&mut frame, 0, 0, &value, true);
        assert_eq!(frame.rows[0].cells[..3].iter().map(|cell| cell.text.as_str()).collect::<String>(), value);
        assert!(frame.rows[0].cells[..3].iter().all(|cell| cell.width == 1 && cell.style.inverse));
        assert_eq!(frame.rows[0].cells[3].text, "!");
        assert_eq!(frame.rows[0].cells[4].text, "N");
    }

    #[test]
    fn retained_grapheme_exactfit_transitions_preserve_status_and_canonical_native_cells() {
        let size = Size {
            cols: 18,
            rows: 2,
            cell_width: 8,
            cell_height: 16,
        };
        let local = Size { cols: 8, ..size };
        let mut native_terminal = bkpr_terminal_engine::Terminal::new(Size { cols: 10, ..size }).unwrap();
        native_terminal.feed(b"\x1b[1;32mNATIVE\x1b[0m\r\ncontent").unwrap();
        let native = native_terminal.snapshot().unwrap();
        let canonical = native.clone();
        let mut ui = crate::UiSurface::new(local);
        let mut renderer = Renderer::default();
        let mut guard = terminal();
        let mut physical = bkpr_terminal_engine::Terminal::new(size).unwrap();
        // The raw Ghostty SDK defaults to legacy scalar geometry. Select its
        // supported grapheme mode to replay a grapheme-aware host such as Kitty.
        physical.feed(b"\x1b[?2027h").unwrap();
        for title in [
            "👩‍💻AB",
            "abcdef",
            "👩‍💻AB",
            "✈\u{fe0f}AB",
            "abcdef",
            "✈\u{fe0f}AB",
            "🇫🇷AB",
            "abcdef",
            "🇫🇷AB",
            "e\u{301}界ABC",
            "abcdef",
            "e\u{301}界ABC",
        ] {
            ui.paint(
                local,
                vec![
                    (Rect { x: 0, y: 0, width: 6, height: 1 }, title.into(), false),
                    (Rect { x: 6, y: 0, width: 1, height: 1 }, "!".into(), true),
                    (Rect { x: 7, y: 0, width: 1, height: 1 }, "│".into(), false),
                ],
                None,
            );
            let scene = Scene {
                size,
                surfaces: vec![
                    Surface {
                        id: "sidebar",
                        rect: Rect { x: 0, y: 0, width: 8, height: 2 },
                        frame: &ui.frame,
                        palette: None,
                        selection: &[],
                        search: &[],
                        focused: false,
                        faint: false,
                        content: SurfaceContent::Cells,
                    },
                    Surface {
                        id: "native",
                        rect: Rect { x: 8, y: 0, width: 10, height: 2 },
                        frame: &native,
                        palette: None,
                        selection: &[],
                        search: &[],
                        focused: false,
                        faint: false,
                        content: SurfaceContent::Cells,
                    },
                ],
            };
            let mut bytes = Vec::new();
            renderer.render(&mut bytes, &scene, &ColorProbe::default(), &mut guard).unwrap();
            physical.feed(&bytes).unwrap();
            let observed = physical.snapshot().unwrap();
            for (actual, expected) in observed.rows[0].cells[..8].iter().zip(&ui.frame.rows[0].cells) {
                assert_eq!(
                    (actual.text.trim_end(), actual.width, actual.style.inverse),
                    (expected.text.trim_end(), expected.width, expected.style.inverse),
                    "title {title:?}",
                );
            }
            for (actual, expected) in observed.rows.iter().zip(&native.rows) {
                for (actual, expected) in actual.cells[8..].iter().zip(&expected.cells) {
                    assert_eq!((actual.text.trim_end(), actual.width, actual.style.bold), (expected.text.trim_end(), expected.width, expected.style.bold), "title {title:?}");
                }
            }
            let mut full_renderer = Renderer::default();
            let mut full_guard = terminal();
            let mut full_bytes = Vec::new();
            full_renderer.render(&mut full_bytes, &scene, &ColorProbe::default(), &mut full_guard).unwrap();
            let mut full_physical = bkpr_terminal_engine::Terminal::new(size).unwrap();
            full_physical.feed(b"\x1b[?2027h").unwrap();
            full_physical.feed(&full_bytes).unwrap();
            assert_eq!(observed.rows, full_physical.snapshot().unwrap().rows, "title {title:?}");
            let mut idle = Vec::new();
            renderer.render(&mut idle, &scene, &ColorProbe::default(), &mut guard).unwrap();
            assert!(idle.is_empty(), "unchanged title {title:?}");
            assert_eq!(native, canonical);
        }
    }
    #[test]
    fn partial_wide_glyph_mutations_preserve_a_valid_grid() {
        let original = || {
            let mut frame = blank(Size { cols: 6, rows: 1, cell_width: 8, cell_height: 16 });
            text(&mut frame, 0, 0, "界ab界", false);
            frame
        };
        for column in [0, 1] {
            let mut frame = original();
            text(&mut frame, column, 0, "x", false);
            assert_eq!(frame.rows[0].cells[usize::from(column)].text, "x");
            assert_eq!(frame.rows[0].cells[usize::from(1 - column)].text, " ");
            assert_eq!(frame.rows[0].cells[usize::from(1 - column)].width, 1);
            assert_eq!(frame.rows[0].cells[2].text, "a");
            assert_eq!(frame.rows[0].cells[4].text, "界");
            assert_eq!(frame.rows[0].cells[5].width, 0);
        }
        let mut frame = original();
        clear(&mut frame, Rect { x: 1, y: 0, width: 1, height: 1 });
        assert_eq!(frame.rows[0].cells[0].text, " ");
        assert_eq!(frame.rows[0].cells[0].width, 1);
        assert_eq!(frame.rows[0].cells[1].width, 1);
        assert_eq!(frame.rows[0].cells[2].text, "a");
        let unchanged = frame.clone();
        clear(&mut frame, Rect { x: 5, y: 0, width: 0, height: 1 });
        text(&mut frame, 5, 0, "界", false);
        text(&mut frame, 5, 0, "\u{301}", false);
        assert_eq!(frame, unchanged);
    }
    fn terminal() -> std::mem::ManuallyDrop<TerminalGuard> {
        std::mem::ManuallyDrop::new(TerminalGuard {
            graphics: GraphicsState::new(1000),
            kitty_keyboard: false,
            clipboard_mode: None,
            requested_clipboard_mode: None,
            theme_mode: None,
            background: background::Background::default(),
            notification_probe: crate::notification::Probe::default(),
            notifications: VecDeque::new(),
            observed_focus: None,
            drop_device: crate::dnd::Device::default(),
            scaled_text: scaled_text::Probe::default(),
            fence: None,
        })
    }

    #[test]
    fn scaled_glyph_measurement_accepts_nerd_font_scalars_but_not_unsafe_text() {
        for glyph in ['\u{f15c}', '\u{f0214}', 'A', '\\'] {
            let marker = ScaledGlyph::new(1, 2, glyph).unwrap();
            assert_eq!(marker.bounds(), Rect { x: 1, y: 2, width: 2, height: 2 });
            assert_eq!(marker.at_scale(3, 5, 3).unwrap().bounds(), Rect { x: 3, y: 5, width: 3, height: 3 });
            assert!(marker.at_scale(u16::MAX - 1, 0, 2).is_none());
            assert!(marker.at_scale(0, u16::MAX, 2).is_none());
            assert!(marker.at_scale(0, 0, 4).is_none());
        }
        let wide = ScaledGlyph::new(0, 0, '界').unwrap();
        assert_eq!(wide.native_width(), 2);
        assert_eq!(wide.bounds().width, 4);
        assert_eq!(wide.at_scale(0, 0, 3).unwrap().bounds().width, 6);
        for glyph in ['\x07', '\x1b', '\u{009c}', '\u{0301}', '\u{200d}', '\u{00ad}', '\u{fdd0}', '\u{10eeee}', ' '] {
            assert!(ScaledGlyph::new(0, 0, glyph).is_none(), "{glyph:?}");
        }
    }

    #[test]
    fn scaled_glyph_uses_named_surface_and_requires_the_entire_two_row_slot() {
        let size = Size { cols: 9, rows: 5, cell_width: 8, cell_height: 16 };
        let local = Size { cols: 5, rows: 3, ..size };
        let mut fallback = blank(local);
        text(&mut fallback, 1, 0, "\u{f15c}", false);
        fallback.rows[0].cells[1].style.bold = true;
        fallback.cursor.x = 4;
        fallback.cursor.y = 2;
        fallback.cursor.visible = true;
        let base = Rect { x: 2, y: 1, width: 5, height: 3 };
        let marker = [ScaledGlyph::new(1, 0, '\u{f15c}').unwrap()];
        let host = ColorProbe::default();
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        let annotation_size = Size { cols: 1, rows: 1, ..size };
        let mut annotation = blank(annotation_size);
        text(&mut annotation, 0, 0, "!", false);
        let overlay_rect = Rect { x: 4, y: 2, width: 1, height: 1 };
        let graphic = |layer| {
            let mut frame = graphics_frame(annotation_size);
            frame.images.push(Arc::new(Image {
                id: 1, generation: 1, width: 1, height: 1,
                format: PixelFormat::Rgba, pixels: vec![255; 4], source: None,
            }));
            frame.placements.push(Placement {
                image_id: 1, generation: 1, placement_id: 1, col: 0, row: 0,
                offset_x: 0, offset_y: 1, width: 1, height: 1, source_x: 0, source_y: 0,
                source_width: 1, source_height: 1, layer, z: 0,
            });
            frame
        };
        let underlay = graphic(ImageLayer::BelowText);
        let overlay = graphic(ImageLayer::AboveText);
        let mut scene = Scene {
            size,
            surfaces: vec![Surface {
                id: "card", rect: base, frame: &fallback, palette: None,
                content: SurfaceContent::Cells, selection: &[], search: &[],
                focused: true, faint: false,
            }],
        };
        let draw = |renderer: &mut Renderer, terminal: &mut TerminalGuard, scene: &Scene<'_>| {
            let mut out = Vec::new();
            renderer.render_with_cell_artwork(&mut out, scene, &host, terminal, None, Some(("card", &marker))).unwrap();
            String::from_utf8(out).unwrap()
        };
        let out = draw(&mut renderer, &mut terminal, &scene);
        assert!(out.contains('\u{f15c}'));
        assert!(!out.contains("\x1b]66;"));
        terminal.scaled_text = scaled_text::Probe::confirmed();
        let out = draw(&mut renderer, &mut terminal, &scene);
        let scaled = "\x1b[2;4H\x1b]66;s=2:w=1;\u{f15c}\x1b\\";
        let start = out.find(scaled).unwrap();
        assert!(out[..start].contains("\x1b[1m"), "{out:?}");
        assert!(start < out.rfind("\x1b[4;7H").unwrap());
        assert!(draw(&mut renderer, &mut terminal, &scene).is_empty());

        scene.surfaces.push(Surface {
            id: "feedback",
            rect: overlay_rect,
            frame: &annotation,
            palette: None,
            content: SurfaceContent::Annotation(Rect { x: 0, y: 0, width: 1, height: 1 }),
            selection: &[], search: &[], focused: false, faint: false,
        });
        let out = draw(&mut renderer, &mut terminal, &scene);
        assert!(!out.contains("\x1b]66;"));
        let retired = out.find("\x1b[2;4H\x1b[X").unwrap();
        assert!(retired < out.find('!').unwrap() && out.contains('\u{f15c}'));
        scene.surfaces.pop();

        let selected = [SelectionSpan { row: 1, start: 2, end: 3 }];
        scene.surfaces[0].selection = &selected;
        assert!(!draw(&mut renderer, &mut terminal, &scene).contains("\x1b]66;"));
        scene.surfaces[0].selection = &[];
        let searched = [SearchSpan { row: 1, start: 2, end: 3, selected: false }];
        scene.surfaces[0].search = &searched;
        assert!(!draw(&mut renderer, &mut terminal, &scene).contains("\x1b]66;"));
        scene.surfaces[0].search = &[];
        scene.surfaces[0].content =
            SurfaceContent::CellsClipped(Rect { x: 0, y: 0, width: 5, height: 1 });
        assert!(!draw(&mut renderer, &mut terminal, &scene).contains("\x1b]66;"));
        scene.surfaces[0].content = SurfaceContent::Cells;
        assert!(draw(&mut renderer, &mut terminal, &scene).contains(scaled));

        scene.surfaces.push(Surface {
            id: "graphic", rect: overlay_rect, frame: &underlay, palette: None,
            content: SurfaceContent::Graphics, selection: &[], search: &[],
            focused: false, faint: false,
        });
        let out = draw(&mut renderer, &mut terminal, &scene);
        assert!(out.contains("\x1b_Ga=p") && !out.contains("\x1b[2;4H"));
        scene.surfaces[1].frame = &overlay;
        let out = draw(&mut renderer, &mut terminal, &scene);
        assert!(out.contains("\x1b[2;4H\x1b[X") && !out.contains("\x1b]66;"));
        let mut strip = graphics_frame(size);
        let mut pixels = vec![255; 4 * 18];
        pixels[4 * 16..].fill(0);
        strip.images.push(Arc::new(Image {
            id: 2, generation: 1, width: 1, height: 18,
            format: PixelFormat::Rgba, pixels, source: None,
        }));
        strip.placements.push(Placement {
            image_id: 2, generation: 1, placement_id: 1, col: 0, row: 0,
            offset_x: 0, offset_y: 0, width: 72, height: 18, source_x: 0,
            source_y: 0, source_width: 1, source_height: 18,
            layer: ImageLayer::AboveText, z: 0,
        });
        scene.surfaces[1].rect = Rect { x: 0, y: 0, width: size.cols, height: size.rows };
        scene.surfaces[1].frame = &strip;
        assert!(draw(&mut renderer, &mut terminal, &scene).contains(scaled));
        let mut shifted = strip.clone();
        shifted.placements[0].offset_y = 1;
        scene.surfaces[1].frame = &shifted;
        let out = draw(&mut renderer, &mut terminal, &scene);
        assert!(out.contains("\x1b[2;4H\x1b[X") && !out.contains("\x1b]66;"));
    }

    #[test]
    fn three_row_scaled_glyph_restores_the_full_footprint_before_smaller_fallbacks() {
        let size = Size {
            cols: 10,
            rows: 4,
            cell_width: 8,
            cell_height: 16,
        };
        let mut frame = blank(size);
        text(&mut frame, 2, 0, "界", false);
        let markers = [ScaledGlyph::new(0, 0, '界').unwrap().at_scale(2, 0, 3).unwrap()];
        let host = ColorProbe::default();
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        terminal.scaled_text = scaled_text::Probe::confirmed();
        let draw = |renderer: &mut Renderer, terminal: &mut TerminalGuard, selection: &[SelectionSpan]| {
            let scene = Scene {
                size,
                surfaces: vec![Surface {
                    id: "card",
                    rect: Rect { x: 0, y: 0, width: size.cols, height: size.rows },
                    frame: &frame,
                    palette: None,
                    content: SurfaceContent::Cells,
                    selection,
                    search: &[],
                    focused: false,
                    faint: false,
                }],
            };
            let mut out = Vec::new();
            renderer.render_with_cell_artwork(&mut out, &scene, &host, terminal, None, Some(("card", &markers))).unwrap();
            String::from_utf8(out).unwrap()
        };
        let three = "\x1b[1;3H\x1b]66;s=3:w=2;界\x1b\\";
        let two = "\x1b[1;3H\x1b]66;s=2:w=2;界\x1b\\";
        let clear = "\x1b[1;3H\x1b[X";
        let out = draw(&mut renderer, &mut terminal, &[]);
        assert!(out.contains(three) && !out.contains(two));

        // The highlight only overlaps the bottom row of the large footprint.
        let third_row = [SelectionSpan { row: 2, start: 7, end: 8 }];
        let out = draw(&mut renderer, &mut terminal, &third_row);
        let retired = out.find(clear).unwrap();
        let middle = out.find("\x1b[2;3H      ").unwrap();
        let bottom = out.find("\x1b[3;3H     ").unwrap();
        assert!(retired < middle && middle < bottom && bottom < out.find(two).unwrap());
        assert!(!out.contains(three));
        assert!(draw(&mut renderer, &mut terminal, &third_row).is_empty());

        let second_row = [SelectionSpan { row: 1, start: 5, end: 6 }];
        let out = draw(&mut renderer, &mut terminal, &second_row);
        assert!(out.find(clear).unwrap() < out.find("\x1b[2;3H").unwrap());
        assert!(out.contains("界") && !out.contains("\x1b]66;"));
        assert!(draw(&mut renderer, &mut terminal, &second_row).is_empty());
        assert!(draw(&mut renderer, &mut terminal, &[]).contains(three));
    }

    #[test]
    fn retiring_scaled_text_restores_underlay_before_lower_row_diffs_and_resize() {
        let size = Size { cols: 12, rows: 4, cell_width: 8, cell_height: 16 };
        let mut fallback = blank(size);
        text(&mut fallback, 3, 0, "界", false);
        text(&mut fallback, 9, 0, "A", false);
        text(&mut fallback, 0, 1, "好", false);
        text(&mut fallback, 7, 1, "字", false);
        let markers = [
            ScaledGlyph::new(9, 0, 'A').unwrap(),
            ScaledGlyph::new(3, 0, '界').unwrap(),
        ];
        let host = ColorProbe::default();
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        terminal.scaled_text = scaled_text::Probe::confirmed();
        let draw = |renderer: &mut Renderer, terminal: &mut TerminalGuard, viewport, frame: &Frame, markers: &[ScaledGlyph]| {
            let scene = Scene {
                size: viewport,
                surfaces: vec![Surface {
                    id: "card", rect: Rect { x: 0, y: 0, width: size.cols, height: size.rows },
                    frame, palette: None, content: SurfaceContent::Cells,
                    selection: &[], search: &[], focused: false, faint: false,
                }],
            };
            let mut out = Vec::new();
            renderer.render_with_cell_artwork(&mut out, &scene, &host, terminal, None, Some(("card", markers))).unwrap();
            String::from_utf8(out).unwrap()
        };
        let scaled_wide = "\x1b[1;4H\x1b]66;s=2:w=2;界\x1b\\";
        let scaled_narrow = "\x1b[1;10H\x1b]66;s=2:w=1;A\x1b\\";
        let retire_wide = "\x1b[1;4H\x1b[X";
        let out = draw(&mut renderer, &mut terminal, size, &fallback, &markers);
        assert!(out.contains(scaled_wide) && out.contains(scaled_narrow));

        // Disjoint ordinary damage on either side does not retire the retained
        // lower half, even though those glyph cells changed on the same row.
        text(&mut fallback, 0, 1, "北", false);
        text(&mut fallback, 7, 1, "南", false);
        let out = draw(&mut renderer, &mut terminal, size, &fallback, &markers);
        assert!(out.find("北").unwrap() < out.find("南").unwrap());
        assert!(!out.contains(retire_wide));
        assert!(!out.contains(scaled_wide));
        assert!(!out.contains("\x1b[1;10H"));

        let out = draw(&mut renderer, &mut terminal, size, &fallback, &markers[..1]);
        assert!(out.find(retire_wide).unwrap() < out.find("界").unwrap());
        assert!(out.contains("\x1b[2;4H    "), "{out:?}");
        assert!(!out.contains("北") && !out.contains("南") && !out.contains("\x1b]66;"));
        assert!(draw(&mut renderer, &mut terminal, size, &fallback, &markers[..1]).is_empty());

        // A new wide glyph crosses the retired footprint's left edge.
        draw(&mut renderer, &mut terminal, size, &fallback, &markers);
        text(&mut fallback, 2, 1, "中", false);
        let out = draw(&mut renderer, &mut terminal, size, &fallback, &markers);
        assert!(out.find(retire_wide).unwrap() < out.find("中").unwrap());
        assert!(out.contains("\x1b[2;3H中"), "{out:?}");
        assert!(!out.contains("\x1b]66;"));

        let resized = Size { cols: 13, ..size };
        let out = draw(&mut renderer, &mut terminal, resized, &fallback, &markers);
        assert!(out.find("\x1b[4;1H\x1b[13X").unwrap() < out.find("中").unwrap());
        assert!(out.contains(scaled_narrow));
    }

    #[test]
    fn cell_artwork_keeps_retained_text_when_only_one_slot_remains_or_artwork_is_withdrawn() {
        let size = Size { cols: 4, rows: 2, cell_width: 1, cell_height: 1 };
        let area = Rect { x: 0, y: 0, width: size.cols, height: size.rows };
        let mut fallback = blank(size);
        text(&mut fallback, 0, 0, "├─A", false);
        let image = Arc::new(Image {
            id: 1, generation: 1, width: 1, height: 1,
            format: PixelFormat::Rgba, pixels: vec![255; 4], source: None,
        });
        let placement = |col, row, placement_id| Placement {
            image_id: image.id, generation: image.generation, placement_id, col, row,
            offset_x: 0, offset_y: 0, width: 1, height: 1, source_x: 0, source_y: 0,
            source_width: 1, source_height: 1, layer: ImageLayer::AboveText, z: 0,
        };
        let mut artwork = CellArtwork::new(size, "text", "artwork");
        artwork.frame.images.push(Arc::clone(&image));
        artwork.frame.placements.extend([placement(0, 0, 1), placement(1, 0, 2)]);
        artwork.groups.push((Rect { width: 2, height: 1, ..area }, 0..2));
        let empty = graphics_frame(size);
        let mut full = graphics_frame(size);
        full.images.push(Arc::clone(&image));
        full.placements.extend(
            (1..geometry::MAX_PLACEMENTS as u32).map(|id| placement(3, 1, id)),
        );
        let mut host = ColorProbe::default();
        let query = host.graphics.begin();
        let id = std::str::from_utf8(&query).unwrap().split("i=").nth(1).unwrap().split(',').next().unwrap();
        host.feed(format!("graphics;Gi={id};OK").as_bytes());
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        for (ordinary, offer, expected) in [
            (&empty, Some(&artwork), [" ", " "]),
            (&full, Some(&artwork), ["├", "─"]),
            (&empty, Some(&artwork), [" ", " "]),
            (&empty, None, ["├", "─"]),
        ] {
            let surface = |id, frame, content| Surface {
                id, frame, content, rect: area, palette: None, selection: &[], search: &[],
                focused: false, faint: false,
            };
            let scene = Scene { size, surfaces: vec![
                surface("text", &fallback, SurfaceContent::Cells),
                surface("artwork", ordinary, SurfaceContent::Graphics),
            ] };
            renderer.render_with_cell_artwork(&mut Vec::new(), &scene, &host, &mut terminal, offer, None).unwrap();
            let cells = &renderer.canvas.as_ref().unwrap().rows[0].cells;
            assert_eq!([cells[0].text.as_str(), cells[1].text.as_str()], expected);
            assert_eq!(cells[2].text, "A");
        }
    }
    #[test]
    fn same_native_image_keys_are_scoped_by_pane_without_copying_pixels() {
        let size = Size {
            cols: 8,
            rows: 3,
            cell_width: 8,
            cell_height: 16,
        };
        let local = Size { cols: 4, ..size };
        let mut left = blank(local);
        let mut right = blank(local);
        for (frame, color) in [
            (&mut left, [255, 0, 0, 255]),
            (&mut right, [0, 255, 0, 255]),
        ] {
            frame.images.push(Arc::new(Image {
                id: 7,
                generation: 1,
                width: 8,
                height: 16,
                format: PixelFormat::Rgba,
                pixels: color.repeat(8 * 16),
                source: None,
            }));
            frame.placements.push(Placement {
                image_id: 7,
                generation: 1,
                placement_id: 1,
                col: 0,
                row: 0,
                offset_x: 0,
                offset_y: 0,
                width: 8,
                height: 16,
                source_x: 0,
                source_y: 0,
                source_width: 8,
                source_height: 16,
                layer: ImageLayer::AboveText,
                z: 0,
            });
            frame.cursor.visible = true;
            frame.cursor.x = 1;
            frame.cursor.y = 1;
        }
        let pixels = left.images[0].pixels.as_ptr();
        let scene = Scene {
            size,
            surfaces: vec![
                Surface {
                    id: "left",
                    rect: Rect {
                        x: 0,
                        y: 0,
                        width: 4,
                        height: 3,
                    },
                    frame: &left,
                    palette: None,
                    selection: &[],
                    search: &[],
                    focused: false,
                    faint: false,
                    content: SurfaceContent::All,
                },
                Surface {
                    id: "right",
                    rect: Rect {
                        x: 4,
                        y: 0,
                        width: 4,
                        height: 3,
                    },
                    frame: &right,
                    palette: None,
                    selection: &[],
                    search: &[],
                    focused: true,
                    faint: false,
                    content: SurfaceContent::All,
                },
            ],
        };
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        let mut bytes = Vec::new();
        renderer
            .render(&mut bytes, &scene, &ColorProbe::default(), &mut terminal)
            .unwrap();
        assert_eq!(renderer.aliases.len(), 2);
        assert_eq!(terminal.graphics.image_ids.len(), 2);
        assert_eq!(left.images[0].pixels.as_ptr(), pixels);
        assert_eq!(Arc::strong_count(&left.images[0]), 1);
        let cursor = &renderer.canvas.as_ref().unwrap().cursor;
        assert!(cursor.visible);
        assert_eq!((cursor.x, cursor.y), (5, 1));
        let global = renderer.aliases[&((0, 0), "right".into(), right.images[0].key())];
        let physical_global = terminal.graphics.image_ids[&global];
        let mut previous_native = renderer.aliases[&((0, 0), "left".into(), left.images[0].key())];
        for (attachment, generation) in [(1, 1), (2, 1), (1, 2)] {
            renderer.set_resource_namespace(attachment, generation, ["left"]);
            renderer
                .render(
                    &mut Vec::new(),
                    &scene,
                    &ColorProbe::default(),
                    &mut terminal,
                )
                .unwrap();
            let native = renderer.aliases[&(
                (attachment, generation),
                "left".into(),
                left.images[0].key(),
            )];
            assert_ne!(
                native, previous_native,
                "a different owner must not reuse native image authority"
            );
            assert_eq!(
                renderer.aliases[&((0, 0), "right".into(), right.images[0].key())],
                global
            );
            assert_eq!(
                terminal.graphics.image_ids[&global], physical_global,
                "global chrome must remain resident"
            );
            assert_eq!(
                scene.hit_test(1, 1),
                Some("left"),
                "resource namespaces do not rewrite hit IDs"
            );
            assert_eq!(left.images[0].pixels.as_ptr(), pixels);
            previous_native = native;
        }
    }
    #[test]
    fn unchanged_scene_reuses_grid_storage_and_emits_no_output() {
        let size = Size {
            cols: 10,
            rows: 3,
            cell_width: 8,
            cell_height: 16,
        };
        let mut frame = blank(size);
        text(&mut frame, 0, 0, "stationary", false);
        let scene = Scene {
            size,
            surfaces: vec![Surface {
                id: "pane",
                rect: Rect {
                    x: 0,
                    y: 0,
                    width: 10,
                    height: 3,
                },
                frame: &frame,
                palette: None,
                selection: &[],
                search: &[],
                focused: true,
                faint: false,
                content: SurfaceContent::All,
            }],
        };
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        renderer
            .render(
                &mut Vec::new(),
                &scene,
                &ColorProbe::default(),
                &mut terminal,
            )
            .unwrap();
        let rows = renderer.canvas.as_ref().unwrap().rows.as_ptr();
        let cells = renderer.canvas.as_ref().unwrap().rows[0].cells.as_ptr();
        let text = renderer.canvas.as_ref().unwrap().rows[0].cells[0]
            .text
            .as_ptr();
        let mut repeated = Vec::new();
        renderer
            .render(&mut repeated, &scene, &ColorProbe::default(), &mut terminal)
            .unwrap();
        assert!(repeated.is_empty());
        assert_eq!(renderer.canvas.as_ref().unwrap().rows.as_ptr(), rows);
        assert_eq!(
            renderer.canvas.as_ref().unwrap().rows[0].cells.as_ptr(),
            cells
        );
        assert_eq!(
            renderer.canvas.as_ref().unwrap().rows[0].cells[0]
                .text
                .as_ptr(),
            text
        );
    }
    #[test]
    fn hidden_focus_anchor_finishes_physical_output_across_navigation_and_focus_changes() {
        let size = Size {
            cols: 16,
            rows: 6,
            cell_width: 8,
            cell_height: 16,
        };
        let mut native = blank(Size { cols: 12, ..size });
        text(&mut native, 0, 0, "native", false);
        native.cursor.x = 2;
        native.cursor.y = 1;
        native.cursor.visible = true;
        let mut sidebar = blank(Size { cols: 4, ..size });
        text(&mut sidebar, 1, 2, "one", true);
        sidebar.cursor.x = 1;
        sidebar.cursor.y = 2;
        let mut popup = blank(Size {
            cols: 7,
            rows: 3,
            ..size
        });
        text(&mut popup, 0, 0, "details", false);
        popup.cursor.x = 1;
        popup.cursor.y = 1;
        popup.cursor.visible = true;
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        let paint = |renderer: &mut Renderer,
                     terminal: &mut TerminalGuard,
                     sidebar: &Frame,
                     popup: &Frame,
                     focus: &str| {
            let scene = Scene {
                size,
                surfaces: vec![
                    Surface {
                        id: "native",
                        rect: Rect {
                            x: 4,
                            y: 0,
                            width: 12,
                            height: 6,
                        },
                        frame: &native,
                        palette: None,
                        selection: &[],
                        search: &[],
                        focused: focus == "native",
                        faint: false,
                        content: SurfaceContent::All,
                    },
                    Surface {
                        id: "sidebar",
                        rect: Rect {
                            x: 0,
                            y: 0,
                            width: 4,
                            height: 6,
                        },
                        frame: sidebar,
                        palette: None,
                        selection: &[],
                        search: &[],
                        focused: focus == "sidebar",
                        faint: false,
                        content: SurfaceContent::Cells,
                    },
                    Surface {
                        id: "popup",
                        rect: Rect {
                            x: 7,
                            y: 2,
                            width: 7,
                            height: 3,
                        },
                        frame: popup,
                        palette: None,
                        selection: &[],
                        search: &[],
                        focused: focus == "modal",
                        faint: false,
                        content: SurfaceContent::Cells,
                    },
                ],
            };
            let mut bytes = Vec::new();
            renderer
                .render(&mut bytes, &scene, &ColorProbe::default(), terminal)
                .unwrap();
            String::from_utf8(bytes).unwrap()
        };
        let first = paint(&mut renderer, &mut terminal, &sidebar, &popup, "sidebar");
        assert!(first.ends_with("\x1b[3;2H\x1b[?2026l"));
        assert!(!first.contains("\x1b[?25h"));
        assert!(!renderer.canvas.as_ref().unwrap().cursor.visible);
        assert!(paint(&mut renderer, &mut terminal, &sidebar, &popup, "sidebar").is_empty());

        // A keyboard selection can move without changing any painted cell.
        sidebar.cursor.y = 4;
        let moved = paint(&mut renderer, &mut terminal, &sidebar, &popup, "sidebar");
        assert!(moved.ends_with("\x1b[5;2H\x1b[?2026l"));
        assert!(!moved.contains("\x1b[?25h"));
        assert_eq!(moved.matches('H').count(), 1);
        text(&mut popup, 0, 2, "updated", false);
        let metadata = paint(&mut renderer, &mut terminal, &sidebar, &popup, "sidebar");
        assert!(metadata.ends_with("\x1b[5;2H\x1b[?2026l"));
        assert!(!metadata.contains("\x1b[?25h"));

        let modal = paint(&mut renderer, &mut terminal, &sidebar, &popup, "modal");
        assert!(modal.contains("\x1b[4;9H\x1b[?25h"));
        assert!(renderer.canvas.as_ref().unwrap().cursor.visible);
        let pane = paint(&mut renderer, &mut terminal, &sidebar, &popup, "native");
        assert!(pane.contains("\x1b[2;7H\x1b[?25h"));
        assert!(renderer.canvas.as_ref().unwrap().cursor.visible);
        let restored = paint(&mut renderer, &mut terminal, &sidebar, &popup, "sidebar");
        assert!(restored.ends_with("\x1b[5;2H\x1b[?2026l"));
        assert!(!restored.contains("\x1b[?25h"));
        assert!(!renderer.canvas.as_ref().unwrap().cursor.visible);
        assert!(paint(&mut renderer, &mut terminal, &sidebar, &popup, "sidebar").is_empty());
    }
    #[test]
    fn hidden_focus_anchor_respects_cell_clip_and_source_bounds() {
        let size = Size {
            cols: 10,
            rows: 4,
            cell_width: 8,
            cell_height: 16,
        };
        let mut source = blank(Size {
            cols: 6,
            rows: 2,
            ..size
        });
        text(&mut source, 0, 0, "A界BC", false);
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        for (x, expected) in [(3, Some(5)), (1, None), (3, Some(5)), (6, None)] {
            source.cursor.x = x;
            let scene = Scene {
                size,
                surfaces: vec![Surface {
                    id: "clipped",
                    rect: Rect {
                        x: 2,
                        y: 1,
                        width: 6,
                        height: 2,
                    },
                    frame: &source,
                    palette: None,
                    content: SurfaceContent::CellsClipped(Rect {
                        x: 2,
                        y: 0,
                        width: 3,
                        height: 1,
                    }),
                    selection: &[],
                    search: &[],
                    focused: true,
                    faint: false,
                }],
            };
            let mut bytes = Vec::new();
            renderer
                .render(&mut bytes, &scene, &ColorProbe::default(), &mut terminal)
                .unwrap();
            let output = String::from_utf8(bytes).unwrap();
            let canvas = renderer.canvas.as_ref().unwrap();
            assert!(!canvas.cursor.visible);
            assert!(!output.contains("\x1b[?25h"));
            // The half-visible wide glyph remains blank, independently of the
            // focused hidden position.
            assert_eq!(canvas.rows[1].cells[4].text, " ");
            assert_eq!(canvas.rows[1].cells[4].width, 1);
            if let Some(x) = expected {
                assert_eq!((canvas.cursor.x, canvas.cursor.y), (x, 1));
                assert!(output.ends_with("\x1b[2;6H\x1b[?2026l"));
            } else {
                assert_eq!((canvas.cursor.x, canvas.cursor.y), (size.cols, size.rows));
                assert!(!output.contains('H'));
            }
        }
    }
    #[test]
    fn passive_opaque_plate_preserves_hidden_anchor_but_occludes_visible_cursor() {
        let size = Size {
            cols: 10,
            rows: 6,
            cell_width: 8,
            cell_height: 16,
        };
        let mut sidebar = blank(size);
        text(&mut sidebar, 1, 2, "selected", true);
        sidebar.cursor.x = 1;
        sidebar.cursor.y = 2;
        let mut plate = blank(size);
        text(&mut plate, 1, 2, "selected", false);
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        for visible in [false, true] {
            sidebar.cursor.visible = visible;
            let scene = Scene {
                size,
                surfaces: vec![
                    Surface {
                        id: "sidebar",
                        rect: Rect {
                            x: 0,
                            y: 0,
                            width: 10,
                            height: 6,
                        },
                        frame: &sidebar,
                        palette: None,
                        content: SurfaceContent::Cells,
                        selection: &[],
                        search: &[],
                        focused: true,
                        faint: false,
                    },
                    Surface {
                        id: "passive-joined-anchor",
                        rect: Rect {
                            x: 0,
                            y: 0,
                            width: 10,
                            height: 6,
                        },
                        frame: &plate,
                        palette: None,
                        content: SurfaceContent::CellsClipped(Rect {
                            x: 1,
                            y: 2,
                            width: 8,
                            height: 1,
                        }),
                        selection: &[],
                        search: &[],
                        focused: false,
                        faint: false,
                    },
                ],
            };
            let mut bytes = Vec::new();
            renderer
                .render(&mut bytes, &scene, &ColorProbe::default(), &mut terminal)
                .unwrap();
            let output = String::from_utf8(bytes).unwrap();
            let canvas = renderer.canvas.as_ref().unwrap();
            assert_eq!((canvas.cursor.x, canvas.cursor.y), (1, 2));
            assert!(!canvas.cursor.visible);
            assert!(!canvas.rows[2].cells[1].style.inverse);
            assert!(!output.contains("\x1b[?25h"));
            if !visible {
                assert!(output.ends_with("\x1b[3;2H\x1b[?2026l"));
            } else {
                // Revealing the source cursor under an unchanged passive
                // plate changes neither its hidden anchor nor physical output.
                assert!(output.is_empty());
            }
        }
    }

    fn effect_frame(size: Size) -> Frame {
        let mut frame = graphics_frame(size);
        frame.images.push(Arc::new(Image {
            id: 9,
            generation: 1,
            width: 1,
            height: 1,
            format: PixelFormat::Rgba,
            pixels: vec![0, 0, 0, 64],
            source: None,
        }));
        frame.placements.push(Placement {
            image_id: 9,
            generation: 1,
            placement_id: 1,
            col: 0,
            row: 0,
            offset_x: 0,
            offset_y: 0,
            width: size.cell_width,
            height: size.cell_height,
            source_x: 0,
            source_y: 0,
            source_width: 1,
            source_height: 1,
            layer: ImageLayer::AboveText,
            z: 0,
        });
        frame
    }
    #[test]
    fn clipped_cells_keep_source_origin_and_bound_wide_glyphs_cursor_hits_and_images() {
        for content in [
            SurfaceContent::CellsClipped as fn(Rect) -> SurfaceContent<'static>,
            SurfaceContent::CellsWithUnderlay,
        ] {
            let size = Size {
                cols: 12,
                rows: 4,
                cell_width: 8,
                cell_height: 16,
            };
            let mut native = blank(size);
            text(&mut native, 0, 1, "............", false);
            let local = Size {
                cols: 6,
                rows: 2,
                ..size
            };
            let mut source = blank(local);
            text(&mut source, 0, 0, "A界BC", false);
            source.cursor.visible = true;
            source.cursor.x = 3;
            source.cursor.y = 0;
            let effects = effect_frame(local);
            source.images = effects.images;
            source.placements = effects.placements;
            let mut scene = Scene {
                size,
                surfaces: vec![
                    Surface {
                        id: "native",
                        rect: Rect {
                            x: 0,
                            y: 0,
                            width: 12,
                            height: 4,
                        },
                        frame: &native,
                        palette: None,
                        content: SurfaceContent::All,
                        selection: &[],
                        search: &[],
                        focused: false,
                        faint: false,
                    },
                    Surface {
                        id: "clipped",
                        rect: Rect {
                            x: 2,
                            y: 1,
                            width: 6,
                            height: 2,
                        },
                        frame: &source,
                        palette: None,
                        content: content(Rect {
                            x: 2,
                            y: 0,
                            width: 3,
                            height: 1,
                        }),
                        selection: &[],
                        search: &[],
                        focused: true,
                        faint: false,
                    },
                ],
            };
            let mut renderer = Renderer::default();
            let mut terminal = terminal();
            renderer
                .render(
                    &mut Vec::new(),
                    &scene,
                    &ColorProbe::default(),
                    &mut terminal,
                )
                .unwrap();
            let canvas = renderer.canvas.as_ref().unwrap();
            assert_eq!(canvas.rows[1].cells[3].text, ".");
            assert_eq!(canvas.rows[1].cells[4].text, " ");
            assert_eq!(canvas.rows[1].cells[4].width, 1);
            assert_eq!(canvas.rows[1].cells[5].text, "B");
            assert_eq!(canvas.rows[1].cells[6].text, "C");
            assert_eq!(canvas.rows[1].cells[7].text, ".");
            assert!(canvas.cursor.visible);
            assert_eq!((canvas.cursor.x, canvas.cursor.y), (5, 1));
            assert!(terminal.graphics.image_ids.is_empty());
            let hits = scene.hit_map();
            for (x, expected) in [(3, "native"), (4, "clipped"), (6, "clipped"), (7, "native")] {
                assert_eq!(scene.hit_test(x, 1), Some(expected));
                assert_eq!(hits.hit_test(x, 1), Some(expected));
            }
            let mut idle = Vec::new();
            renderer
                .render(&mut idle, &scene, &ColorProbe::default(), &mut terminal)
                .unwrap();
            assert!(idle.is_empty());
            scene.surfaces[1].content = content(Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            });
            renderer
                .render(
                    &mut Vec::new(),
                    &scene,
                    &ColorProbe::default(),
                    &mut terminal,
                )
                .unwrap();
            let canvas = renderer.canvas.as_ref().unwrap();
            assert_eq!(canvas.rows[1].cells[2].text, "A");
            assert_eq!(canvas.rows[1].cells[5].text, ".");
            assert!(!canvas.cursor.visible);
        }
    }

    #[test]
    fn clipped_cells_intersect_overflowing_clips_with_source_and_viewport() {
        for content in [
            SurfaceContent::CellsClipped as fn(Rect) -> SurfaceContent<'static>,
            SurfaceContent::CellsWithUnderlay,
        ] {
            let size = Size {
                cols: 10,
                rows: 5,
                cell_width: 8,
                cell_height: 16,
            };
            let source = blank(Size {
                cols: 3,
                rows: 2,
                ..size
            });
            let mut surface = Surface { id: "clipped",
            rect: Rect {
                x: 2,
                y: 1,
                width: 6,
                height: 3,
            },
            frame: &source,
            palette: None,
            content: content(Rect {
                x: 1,
                y: 1,
                width: u16::MAX,
                height: u16::MAX,
            }),
            selection: &[],
            search: &[],
            focused: false,
            faint: false, };
            assert_eq!(
                surface.cell_rect(),
                Some(Rect {
                    x: 3,
                    y: 2,
                    width: 2,
                    height: 1
                })
            );
            surface.content = content(Rect {
                x: u16::MAX,
                y: 0,
                width: u16::MAX,
                height: 1,
            });
            assert_eq!(surface.cell_rect(), None);
            let scene = Scene {
                size,
                surfaces: vec![surface],
            };
            assert_eq!(scene.hit_test(2, 1), None);
            assert_eq!(scene.hit_map().hit_test(2, 1), None);
        }
    }

    #[test]
    fn transparent_effects_preserve_native_cells_cursor_hits_and_idle_damage() {
        let size = Size {
            cols: 8,
            rows: 4,
            cell_width: 8,
            cell_height: 16,
        };
        let rect = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 4,
        };
        let mut native = blank(size);
        text(&mut native, 0, 0, "native", false);
        native.cursor.visible = true;
        native.cursor.x = 3;
        native.cursor.y = 2;
        let original = native.clone();
        let mut effects = effect_frame(size);
        effects.cursor.visible = true;
        let mut scene = Scene {
            size,
            surfaces: vec![
                Surface {
                    id: "native",
                    rect,
                    frame: &native,
                    palette: None,
                    selection: &[],
                    search: &[],
                    focused: true,
                    faint: false,
                    content: SurfaceContent::All,
                },
                Surface {
                    id: "effects",
                    rect,
                    frame: &effects,
                    palette: None,
                    selection: &[],
                    search: &[],
                    focused: true,
                    faint: false,
                    content: SurfaceContent::Graphics,
                },
            ],
        };
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        renderer
            .render(
                &mut Vec::new(),
                &scene,
                &ColorProbe::default(),
                &mut terminal,
            )
            .unwrap();
        assert_eq!(terminal.graphics.image_ids.len(), 1);
        let canvas = renderer.canvas.as_ref().unwrap();
        assert_eq!(canvas.rows[0].cells[0], native.rows[0].cells[0]);
        assert!(canvas.cursor.visible);
        assert_eq!((canvas.cursor.x, canvas.cursor.y), (3, 2));
        assert_eq!(scene.hit_test(0, 0), Some("native"));
        assert_eq!(scene.hit_map().hit_test(0, 0), Some("native"));
        let mut idle = Vec::new();
        renderer
            .render(&mut idle, &scene, &ColorProbe::default(), &mut terminal)
            .unwrap();
        assert!(idle.is_empty());

        // A mode change, without moving the layer, must invalidate opaque
        // coverage and release resources excluded from a cells-only surface.
        scene.surfaces[1].content = SurfaceContent::Cells;
        renderer
            .render(
                &mut Vec::new(),
                &scene,
                &ColorProbe::default(),
                &mut terminal,
            )
            .unwrap();
        assert_eq!(renderer.canvas.as_ref().unwrap().rows[0].cells[0].text, " ");
        assert!(terminal.graphics.image_ids.is_empty());
        assert_eq!(scene.hit_test(0, 0), Some("effects"));
        scene.surfaces[1].content = SurfaceContent::Graphics;
        renderer
            .render(
                &mut Vec::new(),
                &scene,
                &ColorProbe::default(),
                &mut terminal,
            )
            .unwrap();
        assert_eq!(
            renderer.canvas.as_ref().unwrap().rows[0].cells[0],
            native.rows[0].cells[0]
        );
        assert!(renderer.canvas.as_ref().unwrap().cursor.visible);
        assert_eq!(native, original);
    }
    #[test]
    fn transparent_layers_stay_above_native_images_regardless_of_pane_local_depth() {
        let size = Size {
            cols: 8,
            rows: 4,
            cell_width: 8,
            cell_height: 16,
        };
        let rect = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 4,
        };
        let mut native = effect_frame(size);
        native.placements[0].z = i32::MAX;
        let effects = effect_frame(size);
        let scene = Scene {
            size,
            surfaces: vec![
                Surface {
                    id: "native",
                    rect,
                    frame: &native,
                    palette: None,
                    selection: &[],
                    search: &[],
                    focused: true,
                    faint: false,
                    content: SurfaceContent::All,
                },
                Surface {
                    id: "effects",
                    rect,
                    frame: &effects,
                    palette: None,
                    selection: &[],
                    search: &[],
                    focused: false,
                    faint: false,
                    content: SurfaceContent::Graphics,
                },
            ],
        };
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        renderer
            .render(
                &mut Vec::new(),
                &scene,
                &ColorProbe::default(),
                &mut terminal,
            )
            .unwrap();
        let native_key = renderer.aliases[&((0, 0), "native".into(), native.images[0].key())];
        let effect_key = renderer.aliases[&((0, 0), "effects".into(), effects.images[0].key())];
        let depth = |image| {
            terminal
                .graphics
                .projections
                .iter()
                .find(|p| p.image == image)
                .unwrap()
                .z
        };
        assert!(
            depth(native_key) < depth(effect_key),
            "pane-local depth escaped its scene layer"
        );
    }

    fn composite_rgba_projections(
        size: Size,
        projections: &[geometry::Projection],
        image: &Image,
        background: [u8; 3],
    ) -> Vec<[u8; 3]> {
        assert_eq!(image.format, PixelFormat::Rgba);
        let width = size.cols as usize * size.cell_width as usize;
        let height = size.rows as usize * size.cell_height as usize;
        let mut pixels = vec![background; width * height];
        let mut ordered: Vec<_> = projections.iter().collect();
        ordered.sort_by_key(|p| p.z);
        for p in ordered {
            let (w, h) = if let Some(key) = p.derived {
                (key.visible.width, key.visible.height)
            } else if let Some((cols, rows)) = p.cells {
                (
                    cols * size.cell_width - p.offset_x,
                    rows * size.cell_height - p.offset_y,
                )
            } else {
                (p.source.width, p.source.height)
            };
            let key = p.derived.unwrap_or(geometry::DerivedKey {
                image: p.image,
                source: p.source,
                width: w,
                height: h,
                visible: geometry::Rect {
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                },
            });
            let rgba = geometry::raster(image, key).unwrap();
            let left = (p.col * size.cell_width + p.offset_x) as usize;
            let top = (p.row * size.cell_height + p.offset_y) as usize;
            for y in 0..h as usize {
                for x in 0..w as usize {
                    let source = &rgba[(y * w as usize + x) * 4..][..4];
                    let destination = &mut pixels[(top + y) * width + left + x];
                    for c in 0..3 {
                        destination[c] = ((u32::from(source[c]) * u32::from(source[3])
                            + u32::from(destination[c]) * (255 - u32::from(source[3]))
                            + 127)
                            / 255) as u8;
                    }
                }
            }
        }
        pixels
    }

    /// Inspect emitted Kitty placements after decoding them with the native
    /// consumer, using the existing phase-preserving raster projection.
    fn native_material_pixels(frame: &Frame) -> Vec<Option<([u8; 4], bool)>> {
        let size = frame.size;
        let width = (u32::from(size.cols) * size.cell_width) as usize;
        let height = (u32::from(size.rows) * size.cell_height) as usize;
        let mut pixels = vec![None; width * height];
        let prepared = geometry::prepare(frame, size).unwrap();
        for p in prepared.placements {
            let (w, h) = if let Some(key) = p.derived {
                (key.visible.width, key.visible.height)
            } else if let Some((cols, rows)) = p.cells {
                (
                    cols * size.cell_width - p.offset_x,
                    rows * size.cell_height - p.offset_y,
                )
            } else {
                (p.source.width, p.source.height)
            };
            let key = p.derived.unwrap_or(geometry::DerivedKey {
                image: p.image,
                source: p.source,
                width: w,
                height: h,
                visible: geometry::Rect {
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                },
            });
            let rgba = geometry::raster(prepared.images[&p.image], key).unwrap();
            let left = (p.col * size.cell_width + p.offset_x) as usize;
            let top = (p.row * size.cell_height + p.offset_y) as usize;
            for y in 0..h as usize {
                for x in 0..w as usize {
                    let destination = &mut pixels[(top + y) * width + left + x];
                    assert!(
                        destination.is_none(),
                        "feedback duplicated material/shadows"
                    );
                    *destination = Some((
                        rgba[(y * w as usize + x) * 4..][..4].try_into().unwrap(),
                        p.z >= 0,
                    ));
                }
            }
        }
        pixels
    }

    #[test]
    fn feedback_underlays_preserve_native_pixels_sampling_identity_and_popup_occlusion() {
        use bkpr_terminal_engine::Terminal;
        let size = Size {
            cols: 7,
            rows: 5,
            cell_width: 4,
            cell_height: 6,
        };
        let rect = Rect {
            x: 0,
            y: 0,
            width: 7,
            height: 5,
        };
        let vertical = Rect {
            x: 3,
            y: 0,
            width: 1,
            height: 5,
        };
        let horizontal = Rect {
            x: 0,
            y: 2,
            width: 7,
            height: 1,
        };
        let popup_rect = Rect {
            x: 3,
            y: 2,
            width: 2,
            height: 1,
        };
        for (image_width, image_height) in [(20, 24), (7, 5)] {
            let mut native = blank(size);
            text(&mut native, 0, 4, "native", false);
            native.cursor.visible = true;
            native.cursor.x = 1;
            native.cursor.y = 4;
            let mut material = graphics_frame(size);
            material.images.push(Arc::new(Image {
                id: 91,
                generation: 7,
                width: image_width,
                height: image_height,
                format: PixelFormat::Rgba,
                pixels: (0..image_width * image_height)
                    .flat_map(|i| [(i * 17) as u8, (i * 31) as u8, (i * 47) as u8, 128])
                    .collect(),
                source: None,
            }));
            material.placements.push(Placement {
                image_id: 91,
                generation: 7,
                placement_id: 1,
                col: 1,
                row: 0,
                offset_x: 1,
                offset_y: 2,
                width: 20,
                height: 24,
                source_x: 0,
                source_y: 0,
                source_width: image_width,
                source_height: image_height,
                layer: ImageLayer::AboveText,
                z: i32::MAX,
            });
            let source = Arc::clone(&material.images[0]);
            let canonical = material.placements.clone();
            let mut feedback = blank(size);
            let mut style = default_style();
            style.foreground_source = ColorSource::Palette(6);
            style.foreground = feedback.palette[6];
            crate::window::paint_edge_feedback(&mut feedback, &[vertical, horizontal], &style);
            let mut popup = blank(popup_rect.size(size));
            text(&mut popup, 0, 0, "PP", false);
            let mut scene = Scene {
                size,
                surfaces: vec![
                    Surface {
                        id: "native",
                        rect,
                        frame: &native,
                        content: SurfaceContent::All,
                        palette: None,
                        selection: &[],
                        search: &[],
                        focused: true,
                        faint: false,
                    },
                    Surface {
                        id: "material",
                        rect,
                        frame: &material,
                        content: SurfaceContent::Graphics,
                        palette: None,
                        selection: &[],
                        search: &[],
                        focused: false,
                        faint: false,
                    },
                ],
            };
            let mut renderer = Renderer::default();
            let mut terminal = terminal();
            let mut consumer = Terminal::new(Size {
                rows: size.rows + 1,
                ..size
            })
            .unwrap();
            let mut output = Vec::new();
            renderer
                .render(&mut output, &scene, &ColorProbe::default(), &mut terminal)
                .unwrap();
            consumer.feed(&output).unwrap();
            let baseline = native_material_pixels(&consumer.snapshot().unwrap());
            let alias = renderer.aliases[&((0, 0), "material".into(), source.key())];
            for (id, segment) in [("vertical", vertical), ("horizontal", horizontal)] {
                scene.surfaces.push(Surface { id,
                rect,
                frame: &feedback,
                content: SurfaceContent::CellsWithUnderlay(segment),
                palette: None,
                selection: &[],
                search: &[],
                focused: false,
                faint: false, });
            }
            output.clear();
            renderer
                .render(&mut output, &scene, &ColorProbe::default(), &mut terminal)
                .unwrap();
            consumer.feed(&output).unwrap();
            let snapshot = consumer.snapshot().unwrap();
            let actual = native_material_pixels(&snapshot);
            assert_eq!(snapshot.rows[2].cells[3].text, "┼");
            let width = usize::from(size.cols) * size.cell_width as usize;
            for (index, (before, after)) in baseline.iter().zip(&actual).enumerate() {
                assert_eq!(
                    before.map(|p| p.0),
                    after.map(|p| p.0),
                    "material pixel {index} changed"
                );
                if let Some((_, above)) = after {
                    let x = (index % width) as u16 / size.cell_width as u16;
                    let y = (index / width) as u16 / size.cell_height as u16;
                    assert_eq!(
                        *above,
                        !vertical.contains(x, y) && !horizontal.contains(x, y)
                    );
                }
            }
            assert!(
                terminal
                    .graphics
                    .projections
                    .iter()
                    .all(|p| p.image == alias)
            );
            assert_eq!(
                renderer.aliases[&((0, 0), "material".into(), source.key())],
                alias
            );
            assert!(Arc::ptr_eq(&material.images[0], &source));
            assert_eq!(material.placements, canonical);
            assert!(renderer.canvas.as_ref().unwrap().cursor.visible);
            assert_eq!(scene.hit_test(3, 2), Some("horizontal"));
            output.clear();
            renderer
                .render(&mut output, &scene, &ColorProbe::default(), &mut terminal)
                .unwrap();
            assert!(output.is_empty(), "retained feedback should be idle");
            scene.surfaces.push(Surface { id: "popup",
            rect: popup_rect,
            frame: &popup,
            content: SurfaceContent::Cells,
            palette: None,
            selection: &[],
            search: &[],
            focused: false,
            faint: false, });
            renderer
                .render(&mut output, &scene, &ColorProbe::default(), &mut terminal)
                .unwrap();
            consumer.feed(&output).unwrap();
            let snapshot = consumer.snapshot().unwrap();
            let covered = native_material_pixels(&snapshot);
            for (index, (before, after)) in actual.iter().zip(&covered).enumerate() {
                let x = (index % width) as u16 / size.cell_width as u16;
                let y = (index / width) as u16 / size.cell_height as u16;
                assert_eq!(
                    *after,
                    if popup_rect.contains(x, y) {
                        None
                    } else {
                        *before
                    }
                );
            }
            assert_eq!(snapshot.rows[2].cells[3].text, "P");
            assert_eq!(scene.hit_map().hit_test(3, 2), Some("popup"));
            // Normal opaque cells must still remove, not demote, images.
            scene.surfaces.pop();
            scene.surfaces[2].content = SurfaceContent::CellsClipped(vertical);
            scene.surfaces[3].content = SurfaceContent::CellsClipped(horizontal);
            output.clear();
            renderer
                .render(&mut output, &scene, &ColorProbe::default(), &mut terminal)
                .unwrap();
            consumer.feed(&output).unwrap();
            let opaque = native_material_pixels(&consumer.snapshot().unwrap());
            for (index, (before, after)) in baseline.iter().zip(&opaque).enumerate() {
                let x = (index % width) as u16 / size.cell_width as u16;
                let y = (index / width) as u16 / size.cell_height as u16;
                assert_eq!(
                    *after,
                    if vertical.contains(x, y) || horizontal.contains(x, y) {
                        None
                    } else {
                        *before
                    }
                );
            }
        }
    }

    #[test]
    fn feedback_demotes_only_earlier_above_text_material_in_original_scene_order() {
        let size = Size {
            cols: 2,
            rows: 2,
            cell_width: 4,
            cell_height: 6,
        };
        let rect = Rect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        };
        let first = effect_frame(size);
        let mut second = effect_frame(size);
        second.placements[0].layer = ImageLayer::BelowText;
        let third = effect_frame(size);
        let later = effect_frame(size);
        let mut background = effect_frame(size);
        background.placements[0].layer = ImageLayer::BelowBackground;
        let feedback = blank(size);
        let image_surface = |id, frame| Surface { id,
        rect,
        frame,
        content: SurfaceContent::Graphics,
        palette: None,
        selection: &[],
        search: &[],
        focused: false,
        faint: false, };
        let scene = Scene {
            size,
            surfaces: vec![
                image_surface("background", &background),
                image_surface("first", &first),
                image_surface("second", &second),
                image_surface("third", &third),
                Surface {
                    id: "feedback",
                    rect,
                    frame: &feedback,
                    palette: None,
                    content: SurfaceContent::CellsWithUnderlay(rect),
                    selection: &[],
                    search: &[],
                    focused: false,
                    faint: false,
                },
                image_surface("later", &later),
            ],
        };
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        renderer
            .render(
                &mut Vec::new(),
                &scene,
                &ColorProbe::default(),
                &mut terminal,
            )
            .unwrap();
        let depth = |id: &str| {
            let key = renderer.aliases[&((0, 0), id.to_owned(), first.images[0].key())];
            let projections: Vec<_> = terminal
                .graphics
                .projections
                .iter()
                .filter(|p| p.image == key)
                .collect();
            assert_eq!(
                projections.len(),
                1,
                "fully covered images need no fragmentation"
            );
            assert!(
                projections[0].derived.is_none(),
                "full demotion must retain resource identity"
            );
            projections[0].z
        };
        assert!(depth("background") < i32::MIN / 2);
        assert!(depth("first") >= i32::MIN / 2);
        assert!(depth("first") < depth("second"));
        assert!(depth("second") < depth("third"));
        assert!(depth("third") < 0);
        assert!(
            depth("later") >= 0,
            "later graphics must not be demoted retroactively"
        );
    }

    #[test]
    fn shared_recessed_frames_preserve_both_contours_independent_of_scene_order() {
        use crate::decoration::{
            DecorationGeometry, DecorationKind, DecorationStyle, PreparedDecoration, atlas_size,
            rasterize,
        };
        let size = Size {
            cols: 20,
            rows: 11,
            cell_width: 8,
            cell_height: 16,
        };
        let screen = Rect {
            x: 0,
            y: 0,
            width: size.cols,
            height: size.rows,
        };
        let upper_rect = Rect {
            height: 6,
            ..screen
        };
        let lower_rect = Rect {
            y: 5,
            height: 6,
            ..screen
        };
        let style = DecorationStyle {
            kind: DecorationKind::Recessed,
            background: [30; 3],
            surface: [20; 3],
            foreground: [200; 3],
            mark: None,
            mark_width_milli: 0,
            mark_frame_px: None,
            transparent_left_gutter: false,
            inset_px: [8, 16],
            outset_px: [0, 0],
            radius_px: 12,
            sigma_milli: 2400,
            offset_milli: [2800, 2800],
            shadow_opacity_milli: 720,
            lip_width_milli: 960,
            lip_highlight_milli: 240,
            lip_shade_milli: 240,
        };
        let cell = [size.cell_width, size.cell_height];
        let [width, height] = atlas_size(style, cell).unwrap();
        let decoration = PreparedDecoration {
            style,
            png: None,
            cell,
            image: Arc::new(Image {
                id: 11,
                generation: 1,
                width,
                height,
                format: PixelFormat::Rgba,
                pixels: rasterize(style, cell).unwrap(),
                source: None,
            }),
        };
        // Match the fork's physical translation: exterior edges move by the
        // row/column excess; shared edges move by complementary half-excess.
        // The shared row is [80,96), with independent ownership at pixel 88.
        let upper_bounds = [0, -8, 160, 100];
        let lower_bounds = [0, 76, 160, 184];
        let full_clip = [0, 0, 160, 176];
        let place = |rect, bounds_px, clip_px| {
            let mut frame = graphics_frame(size);
            assert!(decoration.place_with_geometry(
                &mut frame,
                rect,
                1,
                &[],
                DecorationGeometry { bounds_px, clip_px },
            ));
            frame
        };
        let upper = place(upper_rect, upper_bounds, [0, 0, 160, 88]);
        let lower = place(lower_rect, lower_bounds, [0, 88, 160, 176]);
        let isolated_upper = place(upper_rect, upper_bounds, full_clip);
        let isolated_lower = place(lower_rect, lower_bounds, full_clip);
        let reference = |frame: &Frame| {
            composite_rgba_projections(
                size,
                &geometry::prepare(frame, size)
                    .unwrap()
                    .placements,
                &decoration.image,
                style.background,
            )
        };
        let upper_pixels = reference(&isolated_upper);
        let lower_pixels = reference(&isolated_lower);
        let mut expected = upper_pixels[..88 * 160].to_vec();
        expected.extend_from_slice(&lower_pixels[88 * 160..]);
        // Each content-facing half contains a real curved rim and shadow, not
        // a flat separator that could accidentally satisfy the ownership test.
        for (pixels, y) in [(&upper_pixels, 83), (&lower_pixels, 95)] {
            assert_ne!(pixels[y * 160 + 8], pixels[y * 160 + 80]);
            assert_ne!(pixels[y * 160 + 151], pixels[y * 160 + 80]);
            assert_ne!(pixels[y * 160 + 80], style.background);
        }
        let mut native = blank(size);
        text(&mut native, 1, 1, "upper native", false);
        text(&mut native, 1, 7, "lower native", false);
        native.cursor.x = 2;
        native.cursor.y = 7;
        native.cursor.visible = true;
        let mut scene = Scene {
            size,
            surfaces: vec![
                Surface {
                    id: "native",
                    rect: screen,
                    frame: &native,
                    palette: None,
                    content: SurfaceContent::All,
                    selection: &[],
                    search: &[],
                    focused: true,
                    faint: false,
                },
                Surface {
                    id: "upper",
                    rect: screen,
                    frame: &upper,
                    palette: None,
                    content: SurfaceContent::Graphics,
                    selection: &[],
                    search: &[],
                    focused: false,
                    faint: false,
                },
                Surface {
                    id: "lower",
                    rect: screen,
                    frame: &lower,
                    palette: None,
                    content: SurfaceContent::Graphics,
                    selection: &[],
                    search: &[],
                    focused: false,
                    faint: false,
                },
            ],
        };
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        for _ in 0..2 {
            renderer
                .render(
                    &mut Vec::new(),
                    &scene,
                    &ColorProbe::default(),
                    &mut terminal,
                )
                .unwrap();
            assert_eq!(
                composite_rgba_projections(
                    size,
                    &terminal.graphics.projections,
                    &decoration.image,
                    style.background,
                ),
                expected,
                "one frame's opaque gutter erased its neighbor's contour",
            );
            let canvas = renderer.canvas.as_ref().unwrap();
            assert_eq!(canvas.rows, native.rows);
            assert_eq!(canvas.cursor, native.cursor);
            assert_eq!(scene.hit_test(1, 5), Some("native"));
            scene.surfaces.swap(1, 2);
        }
        let mut popup = blank(Size {
            cols: 2,
            rows: 1,
            ..size
        });
        text(&mut popup, 0, 0, "PP", false);
        scene.surfaces.push(Surface { id: "popup",
        rect: Rect {
            x: 9,
            y: 5,
            width: 2,
            height: 1,
        },
        frame: &popup,
        palette: None,
        content: SurfaceContent::Cells,
        selection: &[],
        search: &[],
        focused: false,
        faint: false, });
        renderer
            .render(
                &mut Vec::new(),
                &scene,
                &ColorProbe::default(),
                &mut terminal,
            )
            .unwrap();
        let covered = composite_rgba_projections(
            size,
            &terminal.graphics.projections,
            &decoration.image,
            style.background,
        );
        for y in 80..96 {
            assert!(
                covered[y * 160 + 72..y * 160 + 88]
                    .iter()
                    .all(|pixel| *pixel == style.background)
            );
        }
        assert_eq!(renderer.canvas.as_ref().unwrap().rows[5].cells[9].text, "P");
        assert_eq!(scene.hit_test(9, 5), Some("popup"));
    }
    #[test]
    fn opaque_popup_clips_transparent_effects_without_stealing_uncovered_hits() {
        let size = Size {
            cols: 8,
            rows: 4,
            cell_width: 8,
            cell_height: 16,
        };
        let rect = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 4,
        };
        let native = blank(size);
        let effects = effect_frame(size);
        let mut popup = blank(Size {
            cols: 1,
            rows: 1,
            ..size
        });
        text(&mut popup, 0, 0, "P", false);
        let mut scene = Scene {
            size,
            surfaces: vec![
                Surface {
                    id: "native",
                    rect,
                    frame: &native,
                    palette: None,
                    selection: &[],
                    search: &[],
                    focused: true,
                    faint: false,
                    content: SurfaceContent::All,
                },
                Surface {
                    id: "effects",
                    rect,
                    frame: &effects,
                    palette: None,
                    selection: &[],
                    search: &[],
                    focused: false,
                    faint: false,
                    content: SurfaceContent::Graphics,
                },
                Surface {
                    id: "popup",
                    rect: Rect {
                        width: 1,
                        height: 1,
                        ..rect
                    },
                    frame: &popup,
                    palette: None,
                    selection: &[],
                    search: &[],
                    focused: false,
                    faint: false,
                    content: SurfaceContent::Cells,
                },
            ],
        };
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        renderer
            .render(
                &mut Vec::new(),
                &scene,
                &ColorProbe::default(),
                &mut terminal,
            )
            .unwrap();
        assert!(terminal.graphics.image_ids.is_empty());
        assert_eq!(renderer.canvas.as_ref().unwrap().rows[0].cells[0].text, "P");
        assert_eq!(scene.hit_map().hit_test(0, 0), Some("popup"));
        assert_eq!(scene.hit_map().hit_test(1, 0), Some("native"));
        scene.surfaces.pop();
        renderer
            .render(
                &mut Vec::new(),
                &scene,
                &ColorProbe::default(),
                &mut terminal,
            )
            .unwrap();
        assert_eq!(terminal.graphics.image_ids.len(), 1);
        assert_eq!(renderer.canvas.as_ref().unwrap().rows[0].cells[0].text, " ");
    }
    #[test]
    fn popup_clipping_keeps_uncovered_image_fragments_and_sampler_phase() {
        let image = ImageKey {
            id: 1,
            generation: 0,
        };
        let source = geometry::Rect {
            x: 0,
            y: 0,
            width: 4,
            height: 4,
        };
        let derived = geometry::DerivedKey {
            image,
            source,
            width: 37,
            height: 23,
            visible: geometry::Rect {
                x: 3,
                y: 4,
                width: 24,
                height: 16,
            },
        };
        let mut projections = vec![geometry::Projection {
            image,
            derived: Some(derived),
            source: geometry::Rect {
                x: 0,
                y: 0,
                width: 24,
                height: 16,
            },
            col: 0,
            row: 0,
            offset_x: 0,
            offset_y: 0,
            cells: None,
            z: 1,
            placement_id: 1,
        }];
        occlude(
            &mut projections,
            Rect {
                x: 1,
                y: 0,
                width: 1,
                height: 1,
            },
            Size {
                cols: 3,
                rows: 1,
                cell_width: 8,
                cell_height: 16,
            },
        )
        .unwrap();
        assert_eq!(projections.len(), 2);
        let mut fragments = projections
            .iter()
            .map(|p| p.derived.unwrap().visible)
            .collect::<Vec<_>>();
        fragments.sort_by_key(|r| r.x);
        assert_eq!(
            fragments,
            vec![
                geometry::Rect {
                    x: 3,
                    y: 4,
                    width: 8,
                    height: 16
                },
                geometry::Rect {
                    x: 19,
                    y: 4,
                    width: 8,
                    height: 16
                }
            ]
        );
        assert!(
            projections
                .iter()
                .all(|p| p.derived.unwrap().source == source)
        );
    }
    #[test]
    fn physical_canvas_keeps_native_default_local_osc11_and_explicit_backgrounds() {
        let size = Size {
            cols: 6,
            rows: 1,
            cell_width: 8,
            cell_height: 16,
        };
        let local = Size { cols: 2, ..size };
        let original = [17, 34, 51];
        let matte = [8, 9, 10];
        let mut panes = Vec::new();
        for (index, input) in [
            b"AA".as_slice(),
            b"\x1b]11;rgb:4444/5555/6666\x1b\\BB",
            b"\x1b[48;2;119;136;153mCC",
        ]
        .into_iter()
        .enumerate()
        {
            let mut native = bkpr_terminal_engine::Terminal::new(local).unwrap();
            native
                .set_theme_colors(Some([220, 220, 220]), Some(original), None, None,
                    |_| Ok::<_, bkpr_terminal_engine::Error>(()))
                .unwrap();
            native.feed(input).unwrap();
            let frame = native.snapshot().unwrap();
            if index == 1 {
                assert_eq!(frame.background, [68, 85, 102]);
                // Native engine owns pane-local OSC 11 queries; they do not
                // travel to the physical terminal or require another SDK API.
                let effects = native.feed(b"\x1b]11;?\x1b\\").unwrap();
                let mut demux = ReplyDemux::default();
                let mut local_probe = ColorProbe::default();
                for effect in effects {
                    if let Effect::PtyWrite(bytes) = effect {
                        for part in demux.feed(&bytes) {
                            if let InputPart::Reply(reply) = part {
                                local_probe.feed(&reply);
                            }
                        }
                    }
                }
                assert_eq!(local_probe.background, Some([68, 85, 102]));
            }
            panes.push(frame);
        }
        let scene = Scene {
            size,
            surfaces: panes
                .iter()
                .enumerate()
                .map(|(index, frame)| Surface { id: ["default", "local", "explicit"][index],
                rect: Rect {
                    x: index as u16 * 2,
                    y: 0,
                    width: 2,
                    height: 1,
                },
                frame,
                palette: None,
                content: SurfaceContent::All,
                selection: &[],
                search: &[],
                focused: false,
                faint: false, })
                .collect(),
        };
        let mut host = ColorProbe {
            truecolor: true,
            foreground: Some([220, 220, 220]),
            background: Some(original),
            ..ColorProbe::default()
        };
        let mut terminal = terminal();
        let mut renderer = Renderer::default();
        let mut physical = bkpr_terminal_engine::Terminal::new(size).unwrap();
        physical
            .set_theme_colors(Some([220, 220, 220]), Some(original), None, None,
                |_| Ok::<_, bkpr_terminal_engine::Error>(()))
            .unwrap();
        let mut bytes = Vec::new();
        terminal
            .set_background(&mut bytes, Some(TerminalBackground { original, matte }))
            .unwrap();
        renderer
            .render(&mut bytes, &scene, &host, &mut terminal)
            .unwrap();
        let output = String::from_utf8_lossy(&bytes);
        for sgr in ["48;2;17;34;51m", "48;2;68;85;102m", "48;2;119;136;153m"] {
            assert!(output.contains(sgr), "{sgr}");
        }
        assert!(!output.contains("\x1b[49m"));
        physical.feed(&bytes).unwrap();
        let frame = physical.snapshot().unwrap();
        assert_eq!(frame.background, matte);
        for (index, rgb) in [original, [68, 85, 102], [119, 136, 153]]
            .into_iter()
            .enumerate()
        {
            assert_eq!(frame.rows[0].cells[index * 2].style.background, rgb);
        }
        assert_eq!(host.background, Some(original));
        // Theme invalidation may clear logical observations before the next
        // ready/fallback decision. Physical ownership is independent evidence.
        host.background = None;
        host.revision += 1;
        bytes.clear();
        renderer
            .render(&mut bytes, &scene, &host, &mut terminal)
            .unwrap();
        let output = String::from_utf8_lossy(&bytes);
        assert!(output.contains("48;2;17;34;51m"));
        assert!(!output.contains("\x1b[49m"));
        physical.feed(&bytes).unwrap();
        assert_eq!(
            physical.snapshot().unwrap().rows[0].cells[0]
                .style
                .background,
            original
        );
        host.background = Some(original);
        host.revision += 1;
        // Even unchanged scene cells must repaint when the physical default
        // changes back. Native defaults regain SGR 49; pane-local colors do not.
        bytes.clear();
        terminal.set_background(&mut bytes, None).unwrap();
        renderer
            .render(&mut bytes, &scene, &host, &mut terminal)
            .unwrap();
        assert!(String::from_utf8_lossy(&bytes).contains("\x1b[49m"));
        physical.feed(&bytes).unwrap();
        let frame = physical.snapshot().unwrap();
        assert_eq!(frame.background, original);
        for (index, rgb) in [original, [68, 85, 102], [119, 136, 153]]
            .into_iter()
            .enumerate()
        {
            assert_eq!(frame.rows[0].cells[index * 2].style.background, rgb);
        }
    }

    #[test]
    fn host_default_overrides_paint_unseeded_panes_natively_on_the_first_frame() {
        let size = Size { cols: 6, rows: 1, cell_width: 8, cell_height: 16 };
        let mut native = bkpr_terminal_engine::Terminal::new(size).unwrap();
        native.feed(b"A\x1b[48;2;119;136;153mB").unwrap();
        let frame = native.snapshot().unwrap();
        assert_eq!(frame.background, [0; 3], "no size owner has seeded defaults");
        for (foreground, background) in [([205, 214, 244], [30, 30, 46]), ([7, 54, 66], [253, 246, 227])] {
            let host = ColorProbe {
                truecolor: true,
                foreground: Some(foreground),
                background: Some(background),
                ..ColorProbe::default()
            };
            let scene = Scene {
                size,
                surfaces: vec![Surface {
                    id: "pane",
                    rect: Rect { x: 0, y: 0, width: 6, height: 1 },
                    frame: &frame,
                    palette: Some(PaletteOverride {
                        foreground: host.foreground,
                        background: host.background,
                        palette: &[],
                        preserve_ansi: 0,
                    }),
                    content: SurfaceContent::All,
                    selection: &[],
                    search: &[],
                    focused: false,
                    faint: false,
                }],
            };
            for matte in [None, Some([8, 9, 10])] {
                let mut physical = bkpr_terminal_engine::Terminal::new(size).unwrap();
                physical
                    .set_theme_colors(Some(foreground), Some(background), None, None,
                        |_| Ok::<_, bkpr_terminal_engine::Error>(()))
                    .unwrap();
                let mut terminal = terminal();
                let mut bytes = Vec::new();
                terminal
                    .set_background(&mut bytes, matte.map(|matte| TerminalBackground { original: background, matte }))
                    .unwrap();
                Renderer::default().render(&mut bytes, &scene, &host, &mut terminal).unwrap();
                assert_eq!(
                    String::from_utf8_lossy(&bytes).contains("\x1b[49m"),
                    matte.is_none(),
                    "host defaults stay native unless a matte replaces them"
                );
                physical.feed(&bytes).unwrap();
                let shown = physical.snapshot().unwrap();
                for (index, cell) in shown.rows[0].cells.iter().enumerate() {
                    let expected = if index == 1 { [119, 136, 153] } else { background };
                    assert_eq!(cell.style.background, expected, "cell {index}, matte {matte:?}");
                    assert_eq!(cell.style.foreground, foreground);
                }
            }
        }
    }

    #[test]
    fn pane_palettes_and_default_backgrounds_are_resolved_before_composition() {
        let size = Size {
            cols: 4,
            rows: 1,
            cell_width: 8,
            cell_height: 16,
        };
        let local = Size { cols: 2, ..size };
        let mut a = blank(local);
        let mut b = blank(local);
        a.palette[1] = [255, 0, 0];
        b.palette[1] = [0, 255, 0];
        a.background = [1, 2, 3];
        b.background = [4, 5, 6];
        a.rows[0].cells[0].style.foreground_source = ColorSource::Palette(1);
        b.rows[0].cells[0].style.foreground_source = ColorSource::Palette(1);
        let scene = Scene {
            size,
            surfaces: vec![
                Surface {
                    id: "a",
                    rect: Rect {
                        x: 0,
                        y: 0,
                        width: 2,
                        height: 1,
                    },
                    frame: &a,
                    palette: None,
                    selection: &[],
                    search: &[],
                    focused: false,
                    faint: false,
                    content: SurfaceContent::All,
                },
                Surface {
                    id: "b",
                    rect: Rect {
                        x: 2,
                        y: 0,
                        width: 2,
                        height: 1,
                    },
                    frame: &b,
                    palette: None,
                    selection: &[],
                    search: &[],
                    focused: false,
                    faint: false,
                    content: SurfaceContent::All,
                },
            ],
        };
        let host = ColorProbe {
            truecolor: true,
            foreground: Some([220, 220, 220]),
            background: Some([24, 24, 24]),
            ..ColorProbe::default()
        };
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        let mut bytes = Vec::new();
        renderer
            .render(&mut bytes, &scene, &host, &mut terminal)
            .unwrap();
        let frame = renderer.canvas.as_ref().unwrap();
        assert_eq!(frame.rows[0].cells[0].style.foreground, [255, 0, 0]);
        assert_eq!(frame.rows[0].cells[2].style.foreground, [0, 255, 0]);
        assert_eq!(frame.rows[0].cells[0].style.background, [1, 2, 3]);
        assert_eq!(frame.rows[0].cells[2].style.background, [4, 5, 6]);
        assert_eq!(
            frame.rows[0].cells[0].style.background_source,
            ColorSource::Default
        );
        let bytes = String::from_utf8(bytes).unwrap();
        for sgr in [
            "38;2;255;0;0m",
            "38;2;0;255;0m",
            "48;2;1;2;3m",
            "48;2;4;5;6m",
        ] {
            assert!(bytes.contains(sgr), "{sgr}");
        }
    }

    #[test]
    fn native_ui_ansi_and_virtual_pane_palettes_keep_distinct_output_semantics() {
        let size = Size {
            cols: 2,
            rows: 1,
            cell_width: 8,
            cell_height: 16,
        };
        let mut ui = crate::UiSurface::new(size);
        ui.paint(
            size,
            vec![(
                Rect {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 1,
                },
                "UI".into(),
                false,
            )],
            None,
        );
        let mut theme = crate::Theme::default();
        theme.update(&ColorProbe::default(), 0, |_| {
            let mut base = std::array::from_fn(|_| default_style());
            base[crate::Role::Error as usize].foreground_source = ColorSource::Palette(1);
            crate::ThemeStyles {
                selected: base.clone(),
                panel: base.clone(),
                base,
            }
        });
        ui.apply_theme(&theme, crate::Role::Error, &[]);
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        let scene = Scene {
            size,
            surfaces: vec![Surface {
                id: "ui",
                rect: Rect {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 1,
                },
                frame: &ui.frame,
                palette: None,
                selection: &[],
                search: &[],
                focused: false,
                faint: false,
                content: SurfaceContent::All,
            }],
        };
        let mut bytes = Vec::new();
        renderer
            .render(&mut bytes, &scene, &ColorProbe::default(), &mut terminal)
            .unwrap();
        let output = String::from_utf8(bytes).unwrap();
        assert!(output.contains("\x1b[31m"));
        assert!(!output.contains("38;2;") && !output.contains("38;5;"));

        let mut pane = blank(size);
        text(&mut pane, 0, 0, "AP", false);
        pane.palette[1] = [210, 45, 60];
        pane.rows[0].cells[0].style.foreground_source = ColorSource::Palette(1);
        let canonical = pane.rows.clone();
        let scene = Scene {
            size,
            surfaces: vec![Surface {
                id: "app",
                rect: Rect {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 1,
                },
                frame: &pane,
                palette: None,
                selection: &[],
                search: &[],
                focused: false,
                faint: false,
                content: SurfaceContent::All,
            }],
        };
        let mut host = ColorProbe {
            truecolor: true,
            ..ColorProbe::default()
        };
        host.feed(b"4;1;rgb:d2/2d/3c");
        let mut bytes = Vec::new();
        renderer
            .render(&mut bytes, &scene, &host, &mut terminal)
            .unwrap();
        assert!(String::from_utf8(bytes).unwrap().contains("\x1b[31m"));
        host.feed(b"4;1;rgb:10/20/30");
        let mut bytes = Vec::new();
        renderer
            .render(&mut bytes, &scene, &host, &mut terminal)
            .unwrap();
        assert!(
            String::from_utf8(bytes)
                .unwrap()
                .contains("38;2;210;45;60m")
        );
        assert_eq!(pane.rows, canonical);
    }

    #[test]
    fn selection_overlay_preserves_canonical_wide_combining_styles_images_and_other_views() {
        let size = Size {
            cols: 12,
            rows: 2,
            cell_width: 8,
            cell_height: 16,
        };
        let local = Size { cols: 6, ..size };
        let mut source = blank(local);
        text(&mut source, 0, 0, "界e\u{301}!", false);
        source.foreground = [15, 25, 35];
        source.background = [45, 55, 65];
        source.palette[1] = [200, 20, 10];
        source.rows[0].cells[0].style.foreground_source = ColorSource::Palette(1);
        source.rows[0].cells[0].style.bold = true;
        source.rows[0].cells[0].hyperlink = Some("https://example.invalid/".into());
        source.rows[0].cells[2].style.inverse = true;
        source.rows[0].cells[2].style.italic = true;
        source.rows[0].cells[2].style.underline = 2;
        source.rows[0].cells[2].style.strikethrough = true;
        source.images.push(Arc::new(Image {
            id: 7,
            generation: 1,
            width: 8,
            height: 16,
            format: PixelFormat::Rgba,
            pixels: [255, 0, 0, 255].repeat(8 * 16),
            source: None,
        }));
        source.placements.push(Placement {
            image_id: 7,
            generation: 1,
            placement_id: 1,
            col: 4,
            row: 1,
            offset_x: 0,
            offset_y: 0,
            width: 8,
            height: 16,
            source_x: 0,
            source_y: 0,
            source_width: 8,
            source_height: 16,
            layer: ImageLayer::BelowText,
            z: 0,
        });
        let canonical_rows = source.rows.clone();
        let canonical_cells = source.rows[0].cells.as_ptr();
        let pixels = source.images[0].pixels.as_ptr();
        let mut scene = Scene {
            size,
            surfaces: vec![
                Surface {
                    id: "selected-view",
                    rect: Rect {
                        x: 0,
                        y: 0,
                        width: 6,
                        height: 2,
                    },
                    frame: &source,
                    palette: None,
                    selection: &[],
                    search: &[],
                    focused: false,
                    faint: false,
                    content: SurfaceContent::All,
                },
                Surface {
                    id: "other-view",
                    rect: Rect {
                        x: 6,
                        y: 0,
                        width: 6,
                        height: 2,
                    },
                    frame: &source,
                    palette: None,
                    selection: &[],
                    search: &[],
                    focused: false,
                    faint: false,
                    content: SurfaceContent::All,
                },
            ],
        };
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        renderer
            .render(
                &mut Vec::new(),
                &scene,
                &ColorProbe::default(),
                &mut terminal,
            )
            .unwrap();
        let canvas_cells = renderer.canvas.as_ref().unwrap().rows[0].cells.as_ptr();
        let spans = [SelectionSpan {
            row: 0,
            start: 1,
            end: 3,
        }];
        scene.surfaces[0].selection = &spans;
        let mut damage = Vec::new();
        renderer
            .render(&mut damage, &scene, &ColorProbe::default(), &mut terminal)
            .unwrap();
        assert!(!damage.is_empty());
        let canvas = renderer.canvas.as_ref().unwrap();
        assert_eq!(canvas.rows[0].cells.as_ptr(), canvas_cells);
        assert_eq!(canvas.rows[0].cells[0].text, "界");
        assert_eq!(canvas.rows[0].cells[0].width, 2);
        assert_eq!(canvas.rows[0].cells[1].width, 0);
        assert_eq!(canvas.rows[0].cells[2].text, "e\u{301}");
        for column in [0, 2] {
            let mut expected = canonical_style(&source.rows[0].cells[column].style, &source);
            expected.inverse = !expected.inverse;
            assert_eq!(canvas.rows[0].cells[column].style, expected);
            assert_eq!(
                canvas.rows[0].cells[column + 6].style,
                canonical_style(&source.rows[0].cells[column].style, &source)
            );
        }
        assert_eq!(canvas.rows[0].cells[0].style, canvas.rows[0].cells[1].style);
        assert_eq!(
            canvas.rows[0].cells[0].hyperlink,
            source.rows[0].cells[0].hyperlink
        );
        assert_eq!(source.rows, canonical_rows);
        assert_eq!(source.rows[0].cells.as_ptr(), canonical_cells);
        assert_eq!(source.images[0].pixels.as_ptr(), pixels);
        assert_eq!(renderer.aliases.len(), 2);
        assert_eq!(terminal.graphics.image_ids.len(), 2);
        let mut unchanged = Vec::new();
        renderer
            .render(
                &mut unchanged,
                &scene,
                &ColorProbe::default(),
                &mut terminal,
            )
            .unwrap();
        assert!(unchanged.is_empty());
        scene.surfaces[0].selection = &[];
        renderer
            .render(
                &mut Vec::new(),
                &scene,
                &ColorProbe::default(),
                &mut terminal,
            )
            .unwrap();
        assert_eq!(
            renderer.canvas.as_ref().unwrap().rows[0].cells[0].style,
            canonical_style(&source.rows[0].cells[0].style, &source)
        );
        let matches = [
            SearchSpan {
                row: 0,
                start: 0,
                end: 4,
                selected: false,
            },
            SearchSpan {
                row: 0,
                start: 1,
                end: 3,
                selected: true,
            },
        ];
        let selection = [SelectionSpan {
            row: 0,
            start: 0,
            end: 1,
        }];
        scene.surfaces[0].search = &matches;
        scene.surfaces[0].selection = &selection;
        renderer
            .render(
                &mut Vec::new(),
                &scene,
                &ColorProbe::default(),
                &mut terminal,
            )
            .unwrap();
        let canvas = renderer.canvas.as_ref().unwrap();
        let mut selected = canonical_style(&source.rows[0].cells[0].style, &source);
        selected.inverse = !selected.inverse;
        assert_eq!(
            canvas.rows[0].cells[0].style, selected,
            "selection overrides both search styles"
        );
        assert_eq!(
            canvas.rows[0].cells[1].style, selected,
            "wide glyph is annotated atomically"
        );
        let mut chosen = canonical_style(&source.rows[0].cells[2].style, &source);
        chosen.inverse = !chosen.inverse;
        chosen.bold = true;
        chosen.underline = chosen.underline.max(1);
        assert_eq!(canvas.rows[0].cells[2].style, chosen);
        let mut ordinary = canonical_style(&source.rows[0].cells[3].style, &source);
        ordinary.underline = ordinary.underline.max(1);
        assert_eq!(canvas.rows[0].cells[3].style, ordinary);
        assert_eq!(canvas.rows[0].cells[2].text, "e\u{301}");
        assert_eq!(
            canvas.rows[0].cells[2 + 6].style,
            canonical_style(&source.rows[0].cells[2].style, &source)
        );
        assert_eq!(source.rows, canonical_rows);
        assert_eq!(source.rows[0].cells.as_ptr(), canonical_cells);
        assert_eq!(source.images[0].pixels.as_ptr(), pixels);
        assert_eq!(renderer.aliases.len(), 2);
        let mut idle = Vec::new();
        renderer
            .render(&mut idle, &scene, &ColorProbe::default(), &mut terminal)
            .unwrap();
        assert!(
            idle.is_empty(),
            "static search annotations must produce no damage"
        );
    }

    #[test]
    fn view_local_faint_preserves_other_view_and_canonical_styles_through_dismissal() {
        let size = Size {
            cols: 4,
            rows: 1,
            cell_width: 8,
            cell_height: 16,
        };
        let mut source = blank(Size { cols: 2, ..size });
        text(&mut source, 0, 0, "AB", false);
        source.rows[0].cells[0].style.bold = true;
        source.rows[0].cells[0].style.italic = true;
        source.rows[0].cells[1].style.faint = true;
        let canonical = source.rows.clone();
        let mut scene = Scene {
            size,
            surfaces: vec![
                Surface {
                    id: "first",
                    rect: Rect {
                        x: 0,
                        y: 0,
                        width: 2,
                        height: 1,
                    },
                    frame: &source,
                    palette: None,
                    selection: &[],
                    search: &[],
                    focused: false,
                    faint: false,
                    content: SurfaceContent::All,
                },
                Surface {
                    id: "other",
                    rect: Rect {
                        x: 2,
                        y: 0,
                        width: 2,
                        height: 1,
                    },
                    frame: &source,
                    palette: None,
                    selection: &[],
                    search: &[],
                    focused: false,
                    faint: false,
                    content: SurfaceContent::All,
                },
            ],
        };
        let mut renderer = Renderer::default();
        let mut terminal = terminal();
        let host = ColorProbe::default();
        renderer
            .render(&mut Vec::new(), &scene, &host, &mut terminal)
            .unwrap();
        let original = renderer.canvas.as_ref().unwrap().rows.clone();
        scene.surfaces[0].faint = true;
        renderer
            .render(&mut Vec::new(), &scene, &host, &mut terminal)
            .unwrap();
        let canvas = renderer.canvas.as_ref().unwrap();
        let mut expected = original[0].cells[0].style.clone();
        expected.faint = true;
        assert_eq!(canvas.rows[0].cells[0].style, expected);
        assert_eq!(canvas.rows[0].cells[1], original[0].cells[1]);
        assert_eq!(canvas.rows[0].cells[2..], original[0].cells[2..]);
        assert_eq!(source.rows, canonical);
        let mut idle = Vec::new();
        renderer
            .render(&mut idle, &scene, &host, &mut terminal)
            .unwrap();
        assert!(idle.is_empty(), "unchanged modal backdrop must not repaint");
        scene.surfaces[0].faint = false;
        renderer
            .render(&mut Vec::new(), &scene, &host, &mut terminal)
            .unwrap();
        assert_eq!(renderer.canvas.as_ref().unwrap().rows, original);
        assert_eq!(source.rows, canonical);
    }
}
