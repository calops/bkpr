//! Cards with a stable preview column, header and stacked actions.
use crate::button::{self, Button, State as ButtonState};
use crate::decoration::{DecorationGeometry, DecorationKind, DecorationStyle};
use crate::graphics::SvgGraphics;
use crate::image_viewer::{Alignment, fit_placement};
use crate::theme::{Role, Theme};
use crate::{Rect, default_style};
use bkpr_protocol::{ColorSource, Frame, Image};
use std::sync::Arc;

mod content;
pub use content::{Content, pack};

const MATERIAL_IDS: u32 = 64;
const PREVIEW_COLUMNS: u16 = 6;
const PREVIEW_GAP: u16 = 1;
const CONTENT_ROWS: u16 = 3;

/// Number of consecutive placement IDs reserved by one tile and its actions.
pub const PLACEMENT_IDS: u32 = 3 * MATERIAL_IDS;

/// One trusted tile glyph with an optional sRGB color hint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Icon {
    /// Printable scalar used in the ordinary, scaled or header placement. Invalid glyphs are omitted.
    pub glyph: char,
    /// Catalog hue; unknown host colors or capabilities use semantic ink.
    pub color: Option<[u8; 3]>,
}

/// Cell extent of a tile or its content area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dimensions {
    /// Number of columns.
    pub width: u16,
    /// Number of rows.
    pub height: u16,
}

impl Dimensions {
    /// Full card height: one header and two rows for details or actions.
    pub const HEIGHT: u16 = CONTENT_ROWS;

    /// Natural card dimensions, including rims, insets and an optional preview.
    /// `content_width` includes the preferred width of the widest control.
    /// Callers may clamp the result's width to the available columns.
    pub fn card(content_width: u16, preview: bool) -> Self {
        Self {
            width: content_width
                .max(3)
                .saturating_add(2)
                .saturating_add(if preview {
                    PREVIEW_COLUMNS + PREVIEW_GAP
                } else {
                    0
                }),
            height: Self::HEIGHT,
        }
    }
}

/// Trusted presentation for one action. The caller owns the action's behavior.
#[derive(Clone, Copy, Debug)]
pub struct Action {
    /// Sanitized single-line caption.
    pub name: &'static str,
    /// Sanitized icon using at most two terminal cells.
    pub icon: &'static str,
    /// Disabled controls still paint but cannot receive keyboard or pointer activation.
    pub enabled: bool,
}

impl Action {
    fn button(self) -> Button<'static> {
        Button::icon_caption(self.icon, self.name)
    }
}

/// The primary and optional secondary action, in keyboard traversal order.
#[derive(Clone, Copy, Debug)]
pub struct Actions {
    items: [Option<Action>; 2],
    width: u16,
}

impl Actions {
    /// Create one or two actions. Indices are zero-based, primary first.
    pub fn new(primary: Action, secondary: Option<Action>) -> Self {
        let items = [Some(primary), secondary];
        let width = items
            .into_iter()
            .flatten()
            .map(|action| action.button().width())
            .max()
            .unwrap_or(0);
        Self { items, width }
    }

    /// Preferred width for both controls, including caption, icon and side cells.
    pub fn width(self) -> u16 {
        self.width
    }
}

/// Unclipped content geometry and clipped paint/hit bounds for one positioned tile.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    dimensions: Dimensions,
    origin: (u16, i32),
    outer: Rect,
    actions: Actions,
    content_offset: u16,
    content_width: u16,
    preview_width: u16,
}

impl Layout {
    /// Position a card at frame-local `(column, row)`, clipping without reflow.
    /// The row may start above zero. Clamp `dimensions.width` to the available
    /// columns while packing; the clip is for viewport visibility only.
    pub fn new(
        dimensions: Dimensions,
        origin: (u16, i32),
        clip: Rect,
        actions: Actions,
        preview: bool,
    ) -> Option<Self> {
        if dimensions.height != Dimensions::HEIGHT {
            return None;
        }
        let outer = clipped(origin, dimensions.width, dimensions.height, clip)?;
        let rim = u16::from(dimensions.width >= 3);
        let interior = dimensions.width - 2 * rim;
        let preview_width = if preview {
            let available =
                interior.saturating_sub(actions.width().max(3).saturating_add(PREVIEW_GAP));
            if available >= 2 {
                available.min(PREVIEW_COLUMNS)
            } else {
                0
            }
        } else {
            0
        };
        let preview_span = preview_width + u16::from(preview_width != 0) * PREVIEW_GAP;
        Some(Self {
            dimensions,
            origin,
            outer,
            actions,
            content_offset: rim + preview_span,
            content_width: interior - preview_span,
            preview_width,
        })
    }

    /// Visible card footprint, including its rim, preview and content.
    pub fn outer(self) -> Rect {
        self.outer
    }

    /// Unclipped origin of the header and detail column. The row can be negative.
    pub fn text_origin(self) -> (u16, i32) {
        (
            self.origin.0.saturating_add(self.content_offset),
            self.origin.1,
        )
    }

    /// Unclipped width of the header and detail column.
    pub fn text_width(self) -> u16 {
        self.content_width
    }

    /// Visible header (0) or detail (1–2) row, without shifting a left-clipped origin.
    /// When right-clipped, shorten the content to the returned width.
    pub fn text_row(self, index: usize) -> Option<Rect> {
        if index >= usize::from(CONTENT_ROWS) {
            return None;
        }
        let (x, y) = self.text_origin();
        clipped(
            (x, y.saturating_add(index as i32)),
            self.text_width(),
            1,
            self.outer,
        )
        .filter(|row| row.x == x)
    }

    /// Preview slot visible in `viewport`, keeping its full unclipped fitting box.
    /// `viewport` is the graphics surface's bounds in the layout's coordinates.
    pub fn preview(self, viewport: Rect) -> Option<Preview> {
        if self.preview_width == 0 {
            return None;
        }
        let (x, y) = self.preview_origin();
        clipped(
            (x, y),
            self.preview_width,
            CONTENT_ROWS,
            intersection(self.outer, viewport)?,
        )?;
        Some(Preview {
            origin: (
                i32::from(x) - i32::from(viewport.x),
                y - i32::from(viewport.y),
            ),
            width: self.preview_width,
        })
    }

    fn preview_origin(self) -> (u16, i32) {
        (
            self.origin
                .0
                .saturating_add(u16::from(self.dimensions.width >= 3)),
            self.origin.1,
        )
    }

    fn mount_icon(
        self,
        cells: &mut Frame,
        glyph: crate::ScaledGlyph,
        theme: &Theme,
        scaled: &mut Vec<crate::ScaledGlyph>,
    ) -> Option<Rect> {
        let native_width = glyph.native_width();
        let frame = Rect {
            x: 0,
            y: 0,
            width: cells.size.cols,
            height: cells.size.rows,
        };
        let slot = intersection(
            clipped(
                self.preview_origin(),
                self.preview_width,
                CONTENT_ROWS,
                self.outer,
            )?,
            frame,
        )?;
        let scale = slot.height.min(slot.width / native_width);
        if scale == 0 {
            return None;
        }
        let x = slot.x + (slot.width - native_width * scale) / 2;
        let y = slot.y + (slot.height - scale).div_ceil(2);
        let last = x + (native_width - 1);
        crate::text(cells, x, y, glyph.glyph().encode_utf8(&mut [0; 4]), false);
        if let Some(span) = cells
            .rows
            .get_mut(usize::from(y))
            .and_then(|row| row.cells.get_mut(usize::from(x)..=usize::from(last)))
        {
            for cell in span {
                cell.style.clone_from(theme.style(Role::Info));
            }
        }
        if scale >= 2
            && let Some(glyph) = glyph.at_scale(x, y, scale)
        {
            scaled.push(glyph);
        }
        Some(Rect {
            x,
            y,
            width: native_width,
            height: 1,
        })
    }

    fn button(self, index: usize) -> Option<(Action, Rect)> {
        let action = self.actions.items.get(index).copied().flatten()?;
        let rect = self
            .text_row(index + 1)
            .filter(|rect| rect.width == self.content_width)?;
        Some((action, rect))
    }

    /// Fully visible hitbox of an enabled control, independent of hover and focus.
    pub fn action(self, index: usize) -> Option<Rect> {
        let (action, rect) = self.button(index)?;
        action.enabled.then_some(rect)
    }

    /// Move to the next or previous visible, enabled action without wrapping.
    /// With no current action, start at the first or last, respectively.
    pub fn navigate(self, current: Option<usize>, forward: bool) -> Option<usize> {
        let order = if forward { [0, 1] } else { [1, 0] };
        order.into_iter().find(|&index| {
            current.is_none_or(|current| {
                if forward {
                    index > current
                } else {
                    index < current
                }
            }) && self.action(index).is_some()
        })
    }
}

/// A tile's preview slot, local to the graphics viewport.
pub struct Preview {
    origin: (i32, i32),
    width: u16,
}

impl Preview {
    /// Mount immutable preview pixels in the viewport's graphics frame.
    /// The compositor clips the placement without changing its aspect or scale.
    /// Returns whether any pixels were mounted, independent of graphical chrome.
    pub fn mount(self, frame: &mut Frame, image: &Arc<Image>) -> bool {
        let size = frame.size;
        let Some(placement) = fit_placement(
            image,
            size,
            self.origin,
            (self.width, CONTENT_ROWS),
            Alignment::CellEnd {
                vertical_inset: vertical_inset(size.cell_width, size.cell_height),
            },
            0,
        ) else {
            return false;
        };
        if !frame.images.iter().any(|entry| Arc::ptr_eq(entry, image)) {
            frame.images.push(Arc::clone(image));
        }
        frame.placements.push(placement);
        true
    }
}

fn clipped((x, y): (u16, i32), width: u16, height: u16, clip: Rect) -> Option<Rect> {
    let left = clip.x.max(x);
    let top = i32::from(clip.y).max(y);
    let right = clip
        .x
        .saturating_add(clip.width)
        .min(x.saturating_add(width));
    let bottom =
        i32::from(clip.y.saturating_add(clip.height)).min(y.saturating_add(i32::from(height)));
    (left < right && top < bottom).then(|| Rect {
        x: left,
        y: top as u16,
        width: right - left,
        height: (bottom - top) as u16,
    })
}

fn intersection(bounds: Rect, clip: Rect) -> Option<Rect> {
    clipped(
        (bounds.x, i32::from(bounds.y)),
        bounds.width,
        bounds.height,
        clip,
    )
}

/// Pointer, keyboard and capture input for one tile. Dispatch stays with the owning surface.
#[derive(Clone, Copy, Debug, Default)]
pub struct Interaction {
    /// Pointer in the same frame coordinates as the tile layout.
    pub pointer: Option<(u16, u16)>,
    /// Selected keyboard action. Enter should dispatch this action when it is visible.
    pub focused: Option<usize>,
    /// Captured action from a primary press, if the tile still owns the gesture.
    pub pressed: Option<usize>,
}

impl Interaction {
    /// Whether pointer ownership or visible keyboard focus reveals the controls.
    pub fn revealed(self, layout: Layout) -> bool {
        self.focused
            .is_some_and(|index| layout.action(index).is_some())
            || (self
                .pointer
                .is_some_and(|(x, y)| layout.outer.contains(x, y))
                && (0..layout.actions.items.len()).any(|index| layout.button(index).is_some()))
    }

    fn state(self, index: usize, rect: Rect, enabled: bool) -> ButtonState {
        if !enabled {
            return ButtonState::Disabled;
        }
        let pointer = ButtonState::at(rect, self.pointer, self.pressed == Some(index));
        if pointer == ButtonState::Pressed {
            pointer
        } else if let Some(focused) = self.focused {
            if focused == index {
                ButtonState::Hover
            } else {
                ButtonState::Idle
            }
        } else {
            pointer
        }
    }
}

fn vertical_inset(cell_width: u32, cell_height: u32) -> u32 {
    cell_width.min(cell_height) / 5
}

/// A flat tile material for one palette and host cell geometry.
#[derive(Clone, Copy)]
pub struct Materials(DecorationStyle);

impl Materials {
    /// Blend 14% ink into the backdrop and derive the radius from the host cell size.
    pub fn from_palette(fg: [u8; 3], backdrop: [u8; 3], cell_width: u32, cell_height: u32) -> Self {
        let fill = std::array::from_fn(|i| {
            ((14 * u16::from(fg[i]) + 86 * u16::from(backdrop[i]) + 50) / 100) as u8
        });
        Self(DecorationStyle {
            kind: DecorationKind::FlatSurface,
            background: fill,
            surface: fill,
            foreground: fill,
            inset_px: [0; 2],
            outset_px: [0; 2],
            radius_px: (u64::from(cell_width.min(cell_height)) * 3 / 4) as u32,
            sigma_milli: 1,
            offset_milli: [0; 2],
            shadow_opacity_milli: 0,
            lip_width_milli: 0,
            lip_highlight_milli: 0,
            lip_shade_milli: 0,
        })
    }

    /// Include this material in the existing graphics worker's decoration request.
    pub fn style(self) -> DecorationStyle {
        self.0
    }

    fn place(self, graphics: &SvgGraphics, frame: &mut Frame, layout: Layout, base: u32) -> bool {
        self.place_bounds(
            graphics,
            frame,
            layout.origin,
            layout.dimensions,
            layout.outer,
            base,
        )
    }

    fn place_bounds(
        self,
        graphics: &SvgGraphics,
        frame: &mut Frame,
        origin: (u16, i32),
        dimensions: Dimensions,
        outer: Rect,
        base: u32,
    ) -> bool {
        let [cw, ch] = [frame.size.cell_width, frame.size.cell_height];
        if !graphics.is_enabled() || !(2..=512).contains(&cw) || !(2..=512).contains(&ch) {
            return false;
        }
        let (x, y) = origin;
        let [x, y, cw64, ch64] = [i64::from(x), i64::from(y), i64::from(cw), i64::from(ch)];
        let [width, height] = [dimensions.width, dimensions.height].map(i64::from);
        let seam = i64::from(vertical_inset(cw, ch));
        graphics.decorate_window_with_geometry(
            frame,
            outer,
            self.0,
            base,
            &[],
            DecorationGeometry {
                bounds_px: [
                    x * cw64,
                    y * ch64 + seam,
                    (x + width) * cw64,
                    (y + height) * ch64 - seam,
                ],
                clip_px: [
                    u32::from(outer.x) * cw,
                    u32::from(outer.y) * ch,
                    (u32::from(outer.x) + u32::from(outer.width)) * cw,
                    (u32::from(outer.y) + u32::from(outer.height)) * ch,
                ],
            },
        )
    }
}

type Background = ([u8; 3], ColorSource);

struct MountedIcon {
    bounds: Rect,
    color: [u8; 3],
}

/// One positioned card with its original row backgrounds for the rich seams.
pub struct Card {
    /// Shared geometry for caller content, preview and action hits.
    pub layout: Layout,
    underlay: [Option<Background>; CONTENT_ROWS as usize],
    icon: Option<MountedIcon>,
}

impl Card {
    /// Capture the visible underlay before painting the face. The caller should
    /// supply a frame with its backdrop already applied and reserve the layout's
    /// footprint for the card.
    pub fn new(layout: Layout, cells: &Frame) -> Self {
        let outer = layout.outer;
        let right = usize::from(layout.origin.0) + usize::from(layout.dimensions.width - 1);
        let start = usize::from(outer.x);
        let end = (start + usize::from(outer.width)).min(usize::from(cells.size.cols));
        let side = if outer.x > layout.origin.0 && right < end {
            right
        } else {
            start
        };
        let underlay = std::array::from_fn(|i| {
            let y = u16::try_from(layout.origin.1 + i as i32).ok()?;
            if side >= end || !outer.contains(outer.x, y) || y >= cells.size.rows {
                return None;
            }
            let style = &cells.rows.get(usize::from(y))?.cells.get(side)?.style;
            Some((style.background, style.background_source))
        });
        Self {
            layout,
            underlay,
            icon: None,
        }
    }
}

/// Paints a sequence of cards and shared controls using the active scene capabilities.
pub struct RenderContext<'a> {
    cells: &'a mut Frame,
    effects: &'a mut Frame,
    graphics: &'a SvgGraphics,
    theme: &'a Theme,
    buttons: Option<button::Materials>,
    material: Option<Materials>,
    fill: Background,
    backdrop: Background,
    next_base: Option<u32>,
}

impl<'a> RenderContext<'a> {
    /// Use the same theme fill for the plain rectangle and the prepared rounded face.
    /// If either palette input lacks explicit RGB, use the native backdrop source
    /// and do not request a graphical face.
    pub fn new(
        cells: &'a mut Frame,
        effects: &'a mut Frame,
        theme: &'a Theme,
        graphics: &'a SvgGraphics,
        backdrop: ColorSource,
        buttons: Option<button::Materials>,
        base: u32,
    ) -> Self {
        let material = match (theme.ink(Role::Base, false), backdrop) {
            (ColorSource::Rgb(fg), ColorSource::Rgb(bg)) => Some(Materials::from_palette(
                fg,
                bg,
                cells.size.cell_width,
                cells.size.cell_height,
            )),
            _ => None,
        };
        let source = material.map_or(backdrop, |material| ColorSource::Rgb(material.0.surface));
        Self {
            cells,
            effects,
            graphics,
            theme,
            buttons,
            material,
            fill: (theme.resolve_background(source), source),
            backdrop: (theme.resolve_background(backdrop), backdrop),
            next_base: Some(base),
        }
    }
    /// Paint a scrollable metric card with the same active theme, capability and face policy.
    /// Rows are sanitized caller content; the layout determines the sole display-row viewport.
    pub fn paint_metrics<'r>(
        &mut self,
        layout: crate::metric_card::Layout,
        title: &str,
        rows: impl IntoIterator<Item = crate::metric_card::Row<'r>>,
    ) {
        let base = self.next_base;
        self.next_base = base.and_then(|base| base.checked_add(MATERIAL_IDS));
        let outer = layout.outer();
        let graphical = self.effects.size == self.cells.size
            && base.is_some_and(|base| base.checked_add(MATERIAL_IDS - 1).is_some())
            && base.is_some_and(|base| {
                self.material.is_some_and(|material| {
                    material.place_bounds(
                        self.graphics,
                        self.effects,
                        (outer.x, i32::from(outer.y)),
                        Dimensions {
                            width: outer.width,
                            height: outer.height,
                        },
                        outer,
                        base,
                    )
                })
            });
        crate::metric_card::paint(
            self.cells,
            self.theme,
            layout,
            title,
            rows,
            if graphical { self.backdrop } else { self.fill },
        );
    }

    /// Paint after caller content, reserving a disjoint [`PLACEMENT_IDS`] range
    /// even if the card is clipped or falls back to cells. The caller repaints
    /// detail content when controls stop being revealed.
    pub fn paint(&mut self, card: &Card, interaction: Interaction) {
        let base = self.next_base;
        self.next_base = base.and_then(|base| base.checked_add(PLACEMENT_IDS));
        let mut layout = card.layout;
        let frame_bounds = Rect {
            x: 0,
            y: 0,
            width: self.cells.size.cols,
            height: self.cells.size.rows,
        };
        let Some(outer) = intersection(layout.outer, frame_bounds) else {
            return;
        };
        layout.outer = outer;
        let buttons = if interaction.revealed(layout) {
            [0, 1].map(|index| {
                let (action, rect) = layout.button(index)?;
                Some((action, rect, interaction.state(index, rect, action.enabled)))
            })
        } else {
            [None; 2]
        };
        let graphical = base.is_some_and(|base| self.place(layout, &buttons, base));
        self.paint_face(card, layout, graphical);
        self.paint_icon(card, outer);
        for (action, rect, state) in buttons.into_iter().flatten() {
            action.button().paint(
                self.cells,
                rect,
                self.theme.style(Role::Accent),
                state,
                graphical,
            );
        }
    }

    fn paint_face(&mut self, card: &Card, layout: Layout, graphical: bool) {
        let outer = layout.outer;
        let start = usize::from(outer.x);
        let end = start + usize::from(outer.width);
        let has_rim = layout.dimensions.width >= 3;
        let left = usize::from(layout.origin.0);
        let right = left + usize::from(layout.dimensions.width - 1);
        let cap_style = default_style();
        for y in outer.y..outer.y + outer.height {
            let Some(row) = self
                .cells
                .rows
                .get_mut(usize::from(y))
                .and_then(|row| row.cells.get_mut(start..end))
            else {
                continue;
            };
            let (background, source) = if graphical {
                let row = (i32::from(y) - layout.origin.1) as usize;
                card.underlay[row].unwrap_or(self.fill)
            } else {
                self.fill
            };
            for (x, cell) in (start..end).zip(row) {
                if has_rim && (x == left || x == right) {
                    if cell.text != " " {
                        cell.text.clear();
                        cell.text.push(' ');
                    }
                    cell.width = 1;
                    cell.hyperlink = None;
                    cell.style.clone_from(&cap_style);
                }
                cell.style.background = background;
                cell.style.background_source = source;
            }
        }
    }

    fn paint_icon(&mut self, card: &Card, outer: Rect) {
        let Some(icon) = &card.icon else { return };
        let bounds = icon.bounds;
        if !outer.contains(bounds.x, bounds.y)
            || !outer.contains(bounds.x + bounds.width - 1, bounds.y)
        {
            return;
        }
        let start = usize::from(bounds.x);
        let Some(span) = self
            .cells
            .rows
            .get_mut(usize::from(bounds.y))
            .and_then(|row| row.cells.get_mut(start..start + usize::from(bounds.width)))
        else {
            return;
        };
        let ink = self.theme.style(Role::Info);
        // The graphical face uses the same fill below the glyph; the cell
        // backgrounds in that mode show the underlay through the rounded seams.
        let rgb = self.theme.icon_ink(icon.color, self.fill.1);
        for cell in span {
            cell.style.foreground = rgb.unwrap_or(ink.foreground);
            cell.style.foreground_source = rgb.map_or(ink.foreground_source, ColorSource::Rgb);
            cell.style.inverse = rgb.is_none() && ink.inverse;
            cell.style.faint = rgb.is_none() && ink.faint;
        }
    }

    fn place(
        &mut self,
        layout: Layout,
        buttons: &[Option<(Action, Rect, ButtonState)>; 2],
        base: u32,
    ) -> bool {
        let Some(material) = self.material else {
            return false;
        };
        if self.effects.size != self.cells.size || base.checked_add(PLACEMENT_IDS - 1).is_none() {
            return false;
        }
        let images = self.effects.images.len();
        let placements = self.effects.placements.len();
        if !material.place(self.graphics, self.effects, layout, base) {
            return false;
        }
        for (index, button) in buttons.iter().enumerate() {
            let Some((_, rect, state)) = *button else {
                continue;
            };
            if !self.buttons.is_some_and(|materials| {
                materials.place(
                    self.graphics,
                    self.effects,
                    rect,
                    state,
                    base + MATERIAL_IDS * (index as u32 + 1),
                )
            }) {
                self.effects.placements.truncate(placements);
                self.effects.images.truncate(images);
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graphics::SvgAsset;
    use crate::theme::ThemeStyles;
    use bkpr_protocol::{Size, Style};
    use palette::color_difference::Wcag21RelativeContrast;

    fn graphics() -> SvgGraphics {
        static ASSETS: &[SvgAsset] = &[SvgAsset {
            id: 1,
            svg: r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#,
        }];
        SvgGraphics::new(ASSETS, 1, 1).unwrap()
    }

    fn rgb_theme(fg: [u8; 3]) -> Theme {
        let mut theme = Theme::default();
        theme.update(&crate::ColorProbe::default(), 0, |_| ThemeStyles {
            base: std::array::from_fn(|_| Style {
                foreground: fg,
                foreground_source: ColorSource::Rgb(fg),
                ..default_style()
            }),
            selected: std::array::from_fn(|_| default_style()),
            panel: std::array::from_fn(|_| default_style()),
        });
        theme
    }

    fn icon_styles(base_ink: Option<[u8; 3]>) -> ThemeStyles {
        let mut base = std::array::from_fn(|_| default_style());
        if let Some(rgb) = base_ink {
            base[Role::Base as usize].foreground = rgb;
            base[Role::Base as usize].foreground_source = ColorSource::Rgb(rgb);
        }
        for (role, index) in [(Role::Info, 6), (Role::Muted, 8), (Role::Accent, 4)] {
            base[role as usize].foreground_source = ColorSource::Palette(index);
        }
        ThemeStyles {
            base,
            selected: std::array::from_fn(|_| default_style()),
            panel: std::array::from_fn(|_| default_style()),
        }
    }

    fn contrast(foreground: [u8; 3], background: [u8; 3]) -> f64 {
        use crate::color::luminance;
        luminance(foreground).relative_contrast(luminance(background))
    }

    fn at(frame: &Frame, x: u16, y: u16) -> &bkpr_protocol::Cell {
        &frame.rows[usize::from(y)].cells[usize::from(x)]
    }

    const DOWNLOAD: Action = Action {
        name: "Download",
        icon: "\u{f01da}",
        enabled: true,
    };
    const OPEN: Action = Action {
        name: "Open",
        icon: "\u{f03cc}",
        enabled: true,
    };
    const SIZE: Size = Size {
        cols: 32,
        rows: 12,
        cell_width: 10,
        cell_height: 22,
    };
    const FULL: Rect = Rect {
        x: 0,
        y: 0,
        width: SIZE.cols,
        height: SIZE.rows,
    };

    fn card(actions: Actions, origin: (u16, i32), clip: Rect, preview: bool) -> Layout {
        Layout::new(
            Dimensions::card(actions.width(), preview),
            origin,
            clip,
            actions,
            preview,
        )
        .unwrap()
    }

    #[test]
    fn card_contains_preview_header_and_equal_stacked_actions() {
        let actions = Actions::new(DOWNLOAD, Some(OPEN));
        let card = card(actions, (2, 1), FULL, true);
        let outer = card.outer();
        let preview = card.preview(FULL).unwrap();
        let (px, py) = preview.origin;
        let head = card.text_row(0).unwrap();
        let download = card.action(0).unwrap();
        let open = card.action(1).unwrap();
        assert_eq!(outer.height, 3);
        assert_eq!((px, py, preview.width), (3, 1, 6));
        assert_eq!(head.x, px as u16 + preview.width + 1);
        assert_eq!(head.y, py as u16);
        assert_eq!(head.width, actions.width());
        assert_eq!(
            download,
            Rect {
                y: head.y + 1,
                ..head
            }
        );
        assert_eq!(
            open,
            Rect {
                y: head.y + 2,
                ..head
            }
        );
        assert_eq!(open.x + open.width + 1, outer.x + outer.width);
        assert!(!open.contains(px as u16, open.y));
        assert_eq!(card.navigate(None, false), Some(1));
        assert_eq!(card.navigate(Some(1), true), None);
    }

    #[test]
    fn clipping_keeps_fitting_box_and_only_admits_complete_buttons() {
        let actions = Actions::new(DOWNLOAD, Some(OPEN));
        let top = card(actions, (2, -2), FULL, true);
        assert_eq!(top.preview(FULL).unwrap().origin, (3, -2));
        assert_eq!(top.outer().height, 1);
        assert!(top.text_row(0).is_none());
        assert!(top.action(0).is_none());
        assert_eq!(top.action(1).unwrap().y, 0);
        assert_eq!(top.navigate(None, true), Some(1));

        let clip = Rect { width: 19, ..FULL };
        let right = card(actions, (2, 1), clip, true);
        assert!(right.text_row(0).unwrap().width < right.text_width());
        assert_eq!(right.text_origin().0, top.text_origin().0);
        assert!(right.action(0).is_none());
        assert!(right.action(1).is_none());
        let hover = Interaction {
            pointer: Some((2, 1)),
            ..Interaction::default()
        };
        assert!(!hover.revealed(right));
    }

    #[test]
    fn clipped_wide_icon_keeps_its_fallback_without_scaling_into_the_next_row() {
        let actions = Actions::new(DOWNLOAD, Some(OPEN));
        let mut frame = crate::blank(SIZE);
        let mut scaled = Vec::new();
        let content = Content::new(
            ["report".into(), "type".into(), "size".into()],
            &actions,
            Icon {
                glyph: '紙',
                color: None,
            },
        );
        let theme = Theme::default();
        let mount = |layout, frame: &mut Frame, scaled: &mut Vec<_>| {
            content.mount(frame, layout, Interaction::default(), &theme, false, scaled);
        };
        mount(card(actions, (2, 1), FULL, true), &mut frame, &mut scaled);
        let block = scaled[0].bounds();
        assert_eq!((block.width, block.height), (6, 3));
        let mut partial = crate::blank(SIZE);
        scaled.clear();
        mount(
            card(
                actions,
                (2, 1),
                Rect {
                    height: block.y + 2,
                    ..FULL
                },
                true,
            ),
            &mut partial,
            &mut scaled,
        );
        let smaller = scaled[0].bounds();
        assert_eq!((smaller.width, smaller.height), (4, 2));
        let clip = Rect {
            height: block.y + 1,
            ..FULL
        };
        let mut clipped = crate::blank(SIZE);
        scaled.clear();
        mount(card(actions, (2, 1), clip, true), &mut clipped, &mut scaled);
        assert!(scaled.is_empty());
        let row = &clipped.rows[usize::from(block.y)];
        assert!(
            row.cells[usize::from(block.x)..usize::from(block.x + block.width)]
                .iter()
                .any(|cell| cell.text == "紙" && cell.width == 2)
        );
    }

    fn preview_image(width: u32, height: u32) -> Arc<Image> {
        Arc::new(Image {
            id: 1,
            generation: 2,
            width,
            height,
            format: bkpr_protocol::PixelFormat::Rgba,
            pixels: vec![255; (width * height * 4) as usize],
            source: None,
        })
    }

    #[test]
    fn the_same_catalog_ink_reaches_scaled_slot_and_both_headers_only() {
        let raw = [242, 190, 92];
        let actions = Actions::new(DOWNLOAD, Some(OPEN));
        let content = Content::new(
            ["report".into(), "image/png".into(), "1 KiB".into()],
            &actions,
            Icon {
                glyph: '紙',
                color: Some(raw),
            },
        );
        let mut theme = Theme::default();
        let host = crate::ColorProbe {
            truecolor: true,
            ..crate::ColorProbe::default()
        };
        theme.update(&host, 0, |_| icon_styles(Some([235; 3])));
        let graphics = graphics();
        let image = preview_image(160, 107);
        let wide = card(actions, (2, 1), FULL, true);
        let narrow = content
            .layout(Dimensions::card(actions.width(), false), (2, 1), FULL)
            .unwrap();
        assert!(narrow.preview(FULL).is_none());
        let one_row = card(actions, (2, 1), Rect { height: 2, ..FULL }, true);
        for (layout, with_image) in [
            (wide, false),
            (one_row, false),
            (narrow, false),
            (wide, true),
        ] {
            let mut cells = crate::blank(SIZE);
            let mut effects = crate::graphics_frame(SIZE);
            let mut scaled = Vec::new();
            let interaction = Interaction::default();
            let head = layout.text_row(0).unwrap();
            let image_mounted =
                with_image && layout.preview(FULL).unwrap().mount(&mut effects, &image);
            assert_eq!(image_mounted, with_image);
            let mounted = content.mount(
                &mut cells,
                layout,
                interaction,
                &theme,
                image_mounted,
                &mut scaled,
            );
            let backdrop = ColorSource::Rgb([18; 3]);
            RenderContext::new(
                &mut cells,
                &mut effects,
                &theme,
                &graphics,
                backdrop,
                None,
                100,
            )
            .paint(&mounted, interaction);

            let header_icon = with_image || layout.preview(FULL).is_none();
            let icon_x = if header_icon {
                assert!(scaled.is_empty());
                head.x
            } else if layout.outer().height == 1 {
                assert!(scaled.is_empty());
                (layout.outer().x..head.x)
                    .find(|&x| at(&cells, x, head.y).text == "紙")
                    .unwrap()
            } else {
                let [glyph] = scaled.as_slice() else {
                    panic!("expected one scaled glyph, got {scaled:?}");
                };
                let block = glyph.bounds();
                assert_eq!((block.width, block.height, block.y), (6, 3, head.y));
                assert_eq!(glyph.glyph(), '紙');
                block.x
            };
            let icon = at(&cells, icon_x, head.y);
            assert_eq!(icon.text, "紙");
            assert_eq!(icon.style.foreground_source, ColorSource::Rgb(raw));
            assert_eq!(icon.style.foreground, raw);
            assert_eq!(at(&cells, icon_x + 1, head.y).style, icon.style);
            assert_eq!(effects.placements.len(), usize::from(with_image));

            let label_x = head.x + if header_icon { 3 } else { 0 };
            let title = at(&cells, label_x, head.y);
            assert_eq!(title.text, "r");
            assert_eq!(title.style.foreground_source, ColorSource::Palette(6));
            if let Some(details) = layout.text_row(1) {
                let mime = at(&cells, details.x, details.y);
                assert_eq!(mime.text, "i");
                assert_eq!(mime.style.foreground_source, ColorSource::Palette(8));

                let hover = Interaction {
                    pointer: Some((layout.outer().x, head.y)),
                    ..interaction
                };
                RenderContext::new(
                    &mut cells,
                    &mut effects,
                    &theme,
                    &graphics,
                    backdrop,
                    None,
                    100,
                )
                .paint(&mounted, hover);
                let button_icon = at(&cells, details.x + 1, details.y);
                assert_eq!(button_icon.text, DOWNLOAD.icon);
                assert_eq!(button_icon.style.foreground_source, ColorSource::Palette(4));
                assert_eq!(
                    at(&cells, icon_x, head.y).style.foreground_source,
                    ColorSource::Rgb(raw)
                );
            }
        }
    }

    #[test]
    fn low_contrast_ink_is_adapted_to_the_tinted_light_and_dark_faces() {
        let raw = [120, 91, 118];
        let actions = Actions::new(DOWNLOAD, None);
        let content = Content::new(
            ["report".into(), "type".into(), "size".into()],
            &actions,
            Icon {
                glyph: '@',
                color: Some(raw),
            },
        );
        let mut theme = Theme::default();
        let host = crate::ColorProbe {
            truecolor: true,
            ..crate::ColorProbe::default()
        };
        theme.update(&host, 0, |_| icon_styles(Some([0; 3])));
        let graphics = graphics();
        let layout = card(actions, (2, 1), FULL, false);
        let interaction = Interaction::default();
        let mut cells = crate::blank(SIZE);
        let mut effects = crate::graphics_frame(SIZE);
        let mounted = content.mount(
            &mut cells,
            layout,
            interaction,
            &theme,
            false,
            &mut Vec::new(),
        );
        let header = layout.text_row(0).unwrap();
        assert!(contrast(raw, [250; 3]) >= 4.5);
        for (backdrop, face) in [([250; 3], [215; 3]), ([0; 3], [0; 3]), ([250; 3], [215; 3])] {
            RenderContext::new(
                &mut cells,
                &mut effects,
                &theme,
                &graphics,
                ColorSource::Rgb(backdrop),
                None,
                100,
            )
            .paint(&mounted, interaction);
            let style = &at(&cells, header.x, header.y).style;
            assert_eq!(style.background_source, ColorSource::Rgb(face));
            assert_eq!(style.foreground_source, ColorSource::Rgb(style.foreground));
            assert!(contrast(raw, face) < 4.5);
            assert!(contrast(style.foreground, face) >= 4.5);
        }
    }

    #[test]
    fn retained_icon_falls_back_when_truecolor_or_native_face_is_unknown() {
        let raw = [242, 190, 92];
        let actions = Actions::new(DOWNLOAD, None);
        let content = Content::new(
            ["report".into(), "type".into(), "size".into()],
            &actions,
            Icon {
                glyph: '@',
                color: Some(raw),
            },
        );
        let mut theme = Theme::default();
        let graphics = graphics();
        let layout = card(actions, (2, 1), FULL, false);
        let interaction = Interaction::default();
        let mut cells = crate::blank(SIZE);
        let mut effects = crate::graphics_frame(SIZE);
        let header = layout.text_row(0).unwrap();
        let mounted = content.mount(
            &mut cells,
            layout,
            interaction,
            &theme,
            false,
            &mut Vec::new(),
        );
        let mut host = crate::ColorProbe::default();
        host.palette.insert(5, [8; 3]);
        for (truecolor, background, backdrop, colored) in [
            (false, Some([8; 3]), ColorSource::Default, false),
            (true, None, ColorSource::Default, false),
            (true, Some([8; 3]), ColorSource::Default, true),
            (true, None, ColorSource::Default, false),
            (true, None, ColorSource::Palette(4), false),
            (true, None, ColorSource::Palette(5), true),
            (true, None, ColorSource::Rgb([8; 3]), true),
        ] {
            host.truecolor = truecolor;
            host.background = background;
            theme.update(&host, 0, |_| icon_styles(None));
            RenderContext::new(
                &mut cells,
                &mut effects,
                &theme,
                &graphics,
                backdrop,
                None,
                100,
            )
            .paint(&mounted, interaction);
            let style = &at(&cells, header.x, header.y).style;
            let expected = if colored {
                ColorSource::Rgb(raw)
            } else {
                ColorSource::Palette(6)
            };
            assert_eq!(style.foreground_source, expected);
        }
    }

    #[test]
    fn a_scrolled_preview_uses_viewport_local_coordinates_without_rescaling() {
        let actions = Actions::new(DOWNLOAD, Some(OPEN));
        let viewport = Rect {
            x: 5,
            y: 4,
            width: 24,
            height: 6,
        };
        let mut frame = crate::graphics_frame(viewport.size(Size {
            cell_height: 20,
            ..SIZE
        }));
        let image = preview_image(160, 90);
        for row in [4, 3, 2] {
            card(actions, (7, row), viewport, true)
                .preview(viewport)
                .unwrap()
                .mount(&mut frame, &image);
        }
        // The third slot is partly visible but its fitted pixels are above it.
        let [full, partial] = frame.placements.as_slice() else {
            panic!("expected two visible preview placements");
        };
        assert_eq!(
            (full.col, full.row, full.offset_x, full.offset_y),
            (3, 0, 0, 7)
        );
        assert_eq!((full.width, full.height), (60, 33));
        assert_eq!(partial, &bkpr_protocol::Placement { row: -1, ..*full });
        assert_eq!((partial.source_width, partial.source_height), (160, 90));
        assert_eq!(frame.images.len(), 1);
        assert!(Arc::ptr_eq(&frame.images[0], &image));
    }

    #[test]
    fn a_tall_preview_preserves_the_card_gap_and_aligns_to_the_cell_end() {
        let actions = Actions::new(DOWNLOAD, Some(OPEN));
        let mut frame = crate::graphics_frame(SIZE);
        card(actions, (2, 1), FULL, true)
            .preview(FULL)
            .unwrap()
            .mount(&mut frame, &preview_image(40, 80));
        let p = &frame.placements[0];
        assert_eq!((p.col, p.row, p.offset_x, p.offset_y), (4, 1, 9, 2));
        assert_eq!((p.width, p.height), (31, 62));
        assert_eq!((p.source_width, p.source_height), (40, 80));
    }

    #[test]
    fn a_one_column_fitting_box_keeps_the_complete_image() {
        let mut frame = crate::graphics_frame(Size { cols: 1, ..SIZE });
        Preview {
            origin: (0, 0),
            width: 1,
        }
        .mount(&mut frame, &preview_image(6, 30));
        let p = &frame.placements[0];
        assert_eq!((p.width, p.height), (10, 50));
        assert_eq!(p.offset_x + p.width, SIZE.cell_width);
    }

    #[test]
    fn card_captures_visible_right_cap_when_left_cap_is_clipped() {
        let actions = Actions::new(DOWNLOAD, Some(OPEN));
        let clip = Rect { x: 3, ..FULL };
        let layout = card(actions, (2, -1), clip, false);
        let outer = layout.outer();
        let left = usize::from(outer.x);
        let right = left + usize::from(outer.width) - 1;
        let mut frame = crate::blank(SIZE);
        frame.rows[0].cells[left].style.background_source = ColorSource::Palette(4);
        for (row, rgb) in [[10; 3], [20; 3]].into_iter().enumerate() {
            let style = &mut frame.rows[row].cells[right].style;
            style.background = rgb;
            style.background_source = ColorSource::Rgb(rgb);
        }
        assert_eq!(
            Card::new(layout, &frame).underlay,
            [
                None,
                Some(([10; 3], ColorSource::Rgb([10; 3]))),
                Some(([20; 3], ColorSource::Rgb([20; 3]))),
            ]
        );
    }

    #[test]
    fn narrow_cards_drop_preview_before_caption_width_and_keep_rows() {
        let actions = Actions::new(DOWNLOAD, Some(OPEN));
        for width in 1..=Dimensions::card(actions.width(), false).width {
            let dimensions = Dimensions {
                width,
                height: Dimensions::HEIGHT,
            };
            let layout = Layout::new(dimensions, (2, 1), FULL, actions, true).unwrap();
            assert_eq!(layout.outer().width, width);
            assert_eq!(layout.outer().height, Dimensions::HEIGHT);
            assert!(layout.preview(FULL).is_none());
            let first = layout.action(0).unwrap();
            let second = layout.action(1).unwrap();
            assert_eq!(
                second,
                Rect {
                    y: first.y + 1,
                    ..first
                }
            );
            assert!(
                layout
                    .outer()
                    .contains(second.x + second.width - 1, second.y)
            );
        }
    }

    #[test]
    fn narrow_plain_faces_fill_every_cell_with_rgb_or_native_backdrop() {
        let actions = Actions::new(DOWNLOAD, Some(OPEN));
        let graphics = graphics();
        let theme = rgb_theme([100, 150, 200]);
        let mut effects = crate::graphics_frame(SIZE);
        for width in 1..=4 {
            let dimensions = Dimensions {
                width,
                height: Dimensions::HEIGHT,
            };
            let layout = Layout::new(dimensions, (2, 1), FULL, actions, false).unwrap();
            for (backdrop, fill) in [
                (ColorSource::Default, ColorSource::Default),
                (ColorSource::Palette(4), ColorSource::Palette(4)),
                (
                    ColorSource::Rgb([10, 20, 30]),
                    ColorSource::Rgb([23, 38, 54]),
                ),
            ] {
                let mut frame = crate::blank(SIZE);
                let card = Card::new(layout, &frame);
                RenderContext::new(
                    &mut frame,
                    &mut effects,
                    &theme,
                    &graphics,
                    backdrop,
                    None,
                    1,
                )
                .paint(&card, Interaction::default());
                for y in 1_u16..=3 {
                    for x in 2..2 + width {
                        let cell = &frame.rows[usize::from(y)].cells[usize::from(x)];
                        assert_eq!(cell.text, " ");
                        assert_eq!(cell.style.background_source, fill);
                    }
                }
            }
        }
        assert!(effects.placements.is_empty());
    }

    #[test]
    fn idle_paint_preserves_content_and_hover_paints_disabled_control_without_a_hit() {
        let actions = Actions::new(
            DOWNLOAD,
            Some(Action {
                enabled: false,
                ..OPEN
            }),
        );
        let layout = card(actions, (2, 1), FULL, true);
        let header = layout.text_row(0).unwrap();
        let details = layout.text_row(1).unwrap();
        let disabled = layout.text_row(2).unwrap();
        let preview = layout.preview(FULL).unwrap().origin;
        let fg = [100, 150, 200];
        let fill = ColorSource::Rgb([23, 38, 54]);
        let backdrop = ColorSource::Rgb([10, 20, 30]);
        let theme = rgb_theme(fg);
        let graphics = graphics();
        let mut effects = crate::graphics_frame(SIZE);
        let mut frame = crate::blank(SIZE);
        crate::text(&mut frame, header.x, header.y, "界.png", false);
        crate::text(&mut frame, details.x, details.y, "image/png", false);
        crate::text(&mut frame, 1, 1, "X", false);
        let cursor = frame.cursor.clone();
        let card = Card::new(layout, &frame);
        RenderContext::new(
            &mut frame,
            &mut effects,
            &theme,
            &graphics,
            backdrop,
            None,
            1,
        )
        .paint(&card, Interaction::default());
        let outer = layout.outer();
        for y in outer.y..outer.y + outer.height {
            let row = &frame.rows[usize::from(y)].cells;
            let start = usize::from(outer.x);
            let end = start + usize::from(outer.width);
            assert_eq!(row[start].text, " ");
            assert_eq!(row[end - 1].text, " ");
            assert!(
                row[start..end]
                    .iter()
                    .all(|cell| cell.style.background_source == fill && !cell.style.inverse)
            );
        }
        let cell =
            |frame: &Frame, rect: Rect| frame.rows[rect.y as usize].cells[rect.x as usize].clone();
        let title = cell(&frame, header);
        assert_eq!(title.text, "界");
        assert_eq!(title.width, 2);
        assert_eq!(title.style.background_source, fill);
        assert_eq!(cell(&frame, details).text, "i");
        assert_eq!(frame.rows[1].cells[1].text, "X");

        let hover = Interaction {
            pointer: Some((preview.0 as u16, preview.1 as u16)),
            ..Interaction::default()
        };
        assert!(hover.revealed(layout));
        RenderContext::new(
            &mut frame,
            &mut effects,
            &theme,
            &graphics,
            backdrop,
            None,
            1,
        )
        .paint(&card, hover);
        assert_eq!(cell(&frame, header), title);
        let cells = |rect: Rect| {
            let start = usize::from(rect.x);
            &frame.rows[usize::from(rect.y)].cells[start..start + usize::from(rect.width)]
        };
        let primary_cells = cells(details);
        let secondary_cells = cells(disabled);
        assert_eq!(primary_cells[1].text, DOWNLOAD.icon);
        assert!(primary_cells.iter().any(|cell| cell.text == "D"));
        assert_eq!(
            primary_cells[1].style.foreground_source,
            ColorSource::Rgb(fg)
        );
        assert_eq!(primary_cells[1].style.background_source, fill);
        assert!(secondary_cells.iter().any(|cell| cell.text == OPEN.icon));
        assert!(
            secondary_cells
                .iter()
                .any(|cell| cell.text == "O" && cell.style.faint)
        );
        assert!(layout.action(1).is_none());
        assert_eq!(layout.navigate(None, false), Some(0));
        assert_eq!(layout.navigate(Some(0), true), None);
        assert_eq!(frame.cursor, cursor);
    }

    #[test]
    fn fancy_atlas_has_transparent_corners_and_uniform_solid_color() {
        let fill = [23, 38, 54];
        let style = Materials::from_palette(
            [100, 150, 200],
            [10, 20, 30],
            SIZE.cell_width,
            SIZE.cell_height,
        )
        .style();
        let cell = [SIZE.cell_width, SIZE.cell_height];
        let [width, height] = crate::decoration::atlas_size(style, cell).unwrap();
        let pixels = crate::decoration::rasterize(style, cell).unwrap();
        let center = ((height / 2 * width + width / 2) * 4) as usize;
        assert_eq!(pixels[3], 0);
        assert_eq!(&pixels[center..center + 4], &[23, 38, 54, 255]);
        assert!(
            pixels
                .chunks_exact(4)
                .any(|pixel| (1..255).contains(&pixel[3]))
        );
        assert!(
            pixels
                .chunks_exact(4)
                .all(|pixel| pixel[3] == 0 || pixel[..3] == fill)
        );
    }
}
