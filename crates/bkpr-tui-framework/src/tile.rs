//! Compact, clipped tiles with stable geometry and up to two shared buttons.
use crate::button::{self, Button, State as ButtonState};
use crate::decoration::{DecorationGeometry, DecorationKind, DecorationStyle};
use crate::graphics::SvgGraphics;
use crate::{Rect, window};
use bkpr_protocol::{Frame, Size, Style};

const MAX_WIDTH: u16 = 24;
const MAX_HEIGHT: u16 = 6;
const MATERIAL_IDS: u32 = 64;

/// Number of consecutive placement IDs reserved by one tile and its actions.
pub const PLACEMENT_IDS: u32 = 3 * MATERIAL_IDS;

/// Cell extent of a tile or its content area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dimensions {
    /// Number of columns.
    pub width: u16,
    /// Number of rows.
    pub height: u16,
}

impl Dimensions {
    /// Fit an approximately square tile to the column budget using the host's
    /// cell aspect ratio. Unknown pixel metrics use a 1:2 width-to-height ratio.
    pub fn new(available_width: u16, size: Size) -> Self {
        if available_width == 0 {
            return Self {
                width: 0,
                height: 0,
            };
        }
        let [cw, ch] = if size.cell_width == 0 || size.cell_height == 0 {
            [1, 2]
        } else {
            [size.cell_width, size.cell_height].map(u64::from)
        };
        let max_width = available_width.min(MAX_WIDTH);
        let min_width = max_width.min(3);
        let width = ((u64::from(MAX_HEIGHT) * ch + cw / 2) / cw)
            .clamp(u64::from(min_width), u64::from(max_width)) as u16;
        let min_height = if width >= 3 { 4 } else { 2 };
        let height =
            ((u64::from(width) * cw + ch / 2) / ch).clamp(min_height, u64::from(MAX_HEIGHT)) as u16;
        Self { width, height }
    }

    fn inset(self) -> u16 {
        u16::from(self.width >= 3 && self.height >= 3)
    }
}

/// Trusted presentation for one action. The caller owns the action's behavior.
#[derive(Clone, Copy, Debug)]
pub struct Action {
    /// Readable, sanitized action name for text hints and keyboard interaction.
    pub name: &'static str,
    /// Sanitized, single-cell icon; the normal button reserves two icon cells.
    pub icon: &'static str,
}

/// The primary and optional secondary action, in keyboard traversal order.
#[derive(Clone, Copy, Debug)]
pub struct Actions([Option<Action>; 2]);

impl Actions {
    /// Create one or two actions. Indices are zero-based, primary first.
    pub const fn new(primary: Action, secondary: Option<Action>) -> Self {
        Self([Some(primary), secondary])
    }

    /// Readable name of an available action, independent of clipping.
    pub fn name(self, index: usize) -> Option<&'static str> {
        self.0.get(index)?.map(|action| action.name)
    }
}

/// Unclipped content geometry and clipped paint/hit bounds for one positioned tile.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    dimensions: Dimensions,
    origin: (u16, i32),
    outer: Rect,
    buttons: [Option<Rect>; 2],
    icons: [Option<&'static str>; 2],
}

impl Layout {
    /// Position a tile at frame-local `(column, row)`, admitting only visible cells.
    /// A scrolling tile may start above row zero. The clip must be within the frame
    /// to use the returned hit bounds directly. Partially visible buttons have no hitbox.
    pub fn new(
        dimensions: Dimensions,
        origin: (u16, i32),
        clip: Rect,
        actions: Actions,
    ) -> Option<Self> {
        if dimensions.width > MAX_WIDTH || dimensions.height > MAX_HEIGHT {
            return None;
        }
        let outer = clipped(origin, dimensions, clip)?;
        let icons = actions.0.map(|action| action.map(|action| action.icon));
        let mut layout = Self {
            dimensions,
            origin,
            outer,
            buttons: [None; 2],
            icons,
        };
        let (x, y) = layout.body_origin();
        let Dimensions { width, height } = layout.body_dimensions();
        let [primary, secondary] =
            icons.map(|icon| icon.map_or(0, |icon| Button::wide_icon(icon).width()));
        let centered_row = y.saturating_add(i32::from(height.saturating_sub(1) / 2));
        let mut place = |index, x, y, width| {
            let rect = Dimensions { width, height: 1 };
            layout.buttons[index] = clipped((x, y), rect, outer).filter(|r| r.width == width);
        };
        let group = primary.saturating_add(1).saturating_add(secondary);
        if secondary != 0 && group <= width {
            let x = x.saturating_add((width - group) / 2);
            place(0, x, centered_row, primary);
            place(1, x.saturating_add(primary + 1), centered_row, secondary);
        } else if secondary != 0 && height >= 2 {
            let gap = u16::from(height >= 3);
            let y = y.saturating_add(i32::from((height - 2 - gap) / 2));
            let primary = compact_width(width, primary);
            let secondary = compact_width(width, secondary);
            place(0, x.saturating_add((width - primary) / 2), y, primary);
            place(
                1,
                x.saturating_add((width - secondary) / 2),
                y.saturating_add(1 + i32::from(gap)),
                secondary,
            );
        } else if secondary != 0 && width >= 2 {
            let primary = compact_width(width / 2, primary);
            let secondary = compact_width(width - width / 2, secondary);
            let x = x.saturating_add((width - primary - secondary) / 2);
            place(0, x, centered_row, primary);
            place(1, x.saturating_add(primary), centered_row, secondary);
        } else {
            let primary = compact_width(width, primary);
            place(
                0,
                x.saturating_add((width - primary) / 2),
                centered_row,
                primary,
            );
        }
        Some(layout)
    }

    /// Unclipped tile origin; the row may be negative.
    pub fn origin(self) -> (u16, i32) {
        self.origin
    }

    /// Visible tile footprint, including the rim where present.
    pub fn outer(self) -> Rect {
        self.outer
    }

    /// Unclipped content origin; the row may be negative.
    pub fn body_origin(self) -> (u16, i32) {
        let inset = self.dimensions.inset();
        (
            self.origin.0.saturating_add(inset),
            self.origin.1.saturating_add(i32::from(inset)),
        )
    }

    /// Unclipped content extent, excluding the reserved rim.
    pub fn body_dimensions(self) -> Dimensions {
        let rim = 2 * self.dimensions.inset();
        Dimensions {
            width: self.dimensions.width - rim,
            height: self.dimensions.height - rim,
        }
    }

    /// Visible content rectangle, empty when only the rim is visible.
    pub fn body(self) -> Rect {
        clipped(self.body_origin(), self.body_dimensions(), self.outer).unwrap_or_default()
    }

    /// Whole visible hitbox for this action. Its position is independent of hover and focus.
    pub fn action(self, index: usize) -> Option<Rect> {
        *self.buttons.get(index)?
    }

    /// Action index under this point in frame coordinates, regardless of hover state.
    pub fn action_at(self, x: u16, y: u16) -> Option<usize> {
        self.buttons
            .iter()
            .position(|button| button.is_some_and(|rect| rect.contains(x, y)))
    }

    /// Move keyboard focus to the next or previous visible action without wrapping.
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

fn compact_width(available: u16, preferred: u16) -> u16 {
    if available >= preferred {
        preferred
    } else {
        available.min(2)
    }
}

fn clipped((x, y): (u16, i32), dimensions: Dimensions, clip: Rect) -> Option<Rect> {
    let left = clip.x.max(x);
    let top = i32::from(clip.y).max(y);
    let right = clip
        .x
        .saturating_add(clip.width)
        .min(x.saturating_add(dimensions.width));
    let bottom = i32::from(clip.y.saturating_add(clip.height))
        .min(y.saturating_add(i32::from(dimensions.height)));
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
        Dimensions {
            width: bounds.width,
            height: bounds.height,
        },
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
    /// Whether the tile's available controls should be visible.
    pub fn revealed(self, layout: Layout) -> bool {
        self.focused
            .is_some_and(|index| layout.action(index).is_some())
            || self
                .pointer
                .is_some_and(|(x, y)| layout.outer.contains(x, y))
    }

    fn state(self, index: usize, rect: Rect) -> ButtonState {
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

/// A flat tile material for one palette and host cell geometry.
#[derive(Clone, Copy)]
pub struct Materials(DecorationStyle);

impl Materials {
    /// Set the solid fill and derive a rounded radius from the host's physical cell dimensions.
    pub fn new(fill: [u8; 3], cell_width: u32, cell_height: u32) -> Self {
        Self(DecorationStyle {
            kind: DecorationKind::FlatSurface,
            background: fill,
            surface: fill,
            foreground: fill,
            inset_px: [0; 2],
            outset_px: [0; 2],
            radius_px: cell_width.min(cell_height).saturating_mul(3) / 4,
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
        let [cw, ch] = [frame.size.cell_width, frame.size.cell_height];
        if !graphics.is_enabled() || !(2..=512).contains(&cw) || !(2..=512).contains(&ch) {
            return false;
        }
        let (x, y) = layout.origin;
        let [x, y, cw64, ch64] = [i64::from(x), i64::from(y), i64::from(cw), i64::from(ch)];
        let (width, height) = (
            i64::from(layout.dimensions.width),
            i64::from(layout.dimensions.height),
        );
        let outer = layout.outer;
        graphics.decorate_window_with_geometry(
            frame,
            outer,
            self.0,
            base,
            &[],
            DecorationGeometry {
                bounds_px: [x * cw64, y * ch64, (x + width) * cw64, (y + height) * ch64],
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

/// Optional worker-prepared graphics for a paint. Unavailable materials fall back to cells.
pub struct Fancy<'a> {
    /// Shared decoration worker and prepared atlas cache.
    pub graphics: &'a SvgGraphics,
    /// Destination for tile and button placements, in the same coordinates as the cell frame.
    pub effects: &'a mut Frame,
    /// Flat tile fill.
    pub tile: Materials,
    /// Existing shared button faces, matching the button ink used for painting.
    pub buttons: button::Materials,
    /// Start of this tile's disjoint range of [`PLACEMENT_IDS`] placement IDs.
    pub base: u32,
}

/// Retained plain rim geometry. Share one cache across tiles with the same dimensions.
#[derive(Default)]
pub struct Chrome {
    rim: Option<(Dimensions, Vec<window::TextLine>)>,
}

impl Chrome {
    /// Paint the reserved rim and revealed action cells; append ready graphics if supplied.
    /// The caller owns the body content and must restore it when controls disappear.
    /// The rim and buttons preserve the destination's backgrounds and do not own the cursor.
    /// Reserve the rim and clear old tile content before changing layout.
    pub fn paint(
        &mut self,
        cells: &mut Frame,
        mut layout: Layout,
        border: &Style,
        button_ink: &Style,
        interaction: Interaction,
        mut fancy: Option<Fancy<'_>>,
    ) {
        let frame_bounds = Rect {
            x: 0,
            y: 0,
            width: cells.size.cols,
            height: cells.size.rows,
        };
        let Some(outer) = intersection(layout.outer, frame_bounds) else {
            return;
        };
        if layout.outer != outer {
            layout.outer = outer;
            layout.buttons = layout
                .buttons
                .map(|rect| rect.filter(|&rect| intersection(rect, outer) == Some(rect)));
        }
        let graphical = fancy.as_mut().is_some_and(|fancy| {
            fancy.effects.size == cells.size
                && fancy.base.checked_add(PLACEMENT_IDS - 1).is_some()
                && fancy
                    .tile
                    .place(fancy.graphics, fancy.effects, layout, fancy.base)
        });
        self.paint_rim(cells, layout, border, graphical);
        if !interaction.revealed(layout) {
            return;
        }
        for (index, (icon, rect)) in layout.icons.into_iter().zip(layout.buttons).enumerate() {
            let Some((icon, rect)) = icon.zip(rect) else {
                continue;
            };
            let state = interaction.state(index, rect);
            let graphical = graphical
                && fancy.as_mut().is_some_and(|fancy| {
                    fancy.buttons.place(
                        fancy.graphics,
                        fancy.effects,
                        rect,
                        state,
                        fancy.base + MATERIAL_IDS * (index as u32 + 1),
                    )
                });
            let button = if rect.width >= 2 {
                Button::wide_icon(icon)
            } else {
                Button::new(icon)
            };
            button.paint(cells, rect, button_ink, state, graphical);
        }
    }

    fn paint_rim(&mut self, cells: &mut Frame, layout: Layout, border: &Style, graphical: bool) {
        let dimensions = layout.dimensions;
        if dimensions.inset() == 0 {
            return;
        }
        if self
            .rim
            .as_ref()
            .is_none_or(|(cached, _)| *cached != dimensions)
        {
            let size = Size {
                cols: dimensions.width,
                rows: dimensions.height,
                ..cells.size
            };
            self.rim = Some((
                dimensions,
                window::border_rows(size, "", window::Border::Rounded),
            ));
        }
        let Some((_, rim)) = &self.rim else {
            return;
        };
        for (offset, label, _) in rim {
            let x = layout.origin.0.saturating_add(offset.x);
            let y = layout.origin.1.saturating_add(i32::from(offset.y));
            let Some(rect) = clipped(
                (x, y),
                Dimensions {
                    width: offset.width,
                    height: 1,
                },
                layout.outer,
            ) else {
                continue;
            };
            let start = usize::from(rect.x);
            let end = start + usize::from(rect.width);
            let Some(row) = cells
                .rows
                .get_mut(usize::from(rect.y))
                .and_then(|row| row.cells.get_mut(start..end))
            else {
                continue;
            };
            // A border strip consists only of the shared window's single-cell rule glyphs.
            for (cell, glyph) in row
                .iter_mut()
                .zip(label.chars().skip(usize::from(rect.x - x)))
            {
                let (background, source) = (cell.style.background, cell.style.background_source);
                cell.text.clear();
                cell.text.push(if graphical { ' ' } else { glyph });
                cell.width = 1;
                cell.hyperlink = None;
                cell.style.clone_from(border);
                cell.style.background = background;
                cell.style.background_source = source;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::ColorSource;

    const DOWNLOAD: Action = Action {
        name: "Download",
        icon: "󰇚",
    };
    const OPEN: Action = Action {
        name: "Open",
        icon: "󰏌",
    };
    const SIZE: Size = Size {
        cols: 30,
        rows: 12,
        cell_width: 8,
        cell_height: 16,
    };
    const FULL: Rect = Rect {
        x: 0,
        y: 0,
        width: SIZE.cols,
        height: SIZE.rows,
    };

    #[test]
    fn squares_use_measured_cell_aspect_and_fit_the_available_width() {
        let square = Dimensions::new(SIZE.cols, SIZE);
        assert_eq!(
            u32::from(square.width) * SIZE.cell_width,
            u32::from(square.height) * SIZE.cell_height
        );
        let wider = Size {
            cell_width: 12,
            ..SIZE
        };
        let square = Dimensions::new(wider.cols, wider);
        assert_eq!(
            u32::from(square.width) * wider.cell_width,
            u32::from(square.height) * wider.cell_height
        );
        for width in 0..SIZE.cols {
            assert!(Dimensions::new(width, SIZE).width <= width);
        }
    }

    #[test]
    fn controls_have_stable_centered_geometry_and_stop_at_the_tile_boundary() {
        let dimensions = Dimensions::new(SIZE.cols, SIZE);
        let actions = Actions::new(DOWNLOAD, Some(OPEN));
        let pair = Layout::new(dimensions, (2, 1), FULL, actions).unwrap();
        let download = pair.action(0).unwrap();
        let open = pair.action(1).unwrap();
        assert_eq!(download.y, open.y);
        assert_eq!(pair.navigate(Some(0), false), None);
        assert_eq!(download.x + download.width + 1, open.x);
        assert_eq!(pair.action_at(open.x, open.y), Some(1));
        assert_eq!(
            actions.name(pair.navigate(Some(0), true).unwrap()),
            Some("Open")
        );
        assert_eq!(pair.navigate(Some(1), true), None);
        assert_eq!(pair.navigate(None, false), Some(1));
        let one = Layout::new(dimensions, (2, 1), FULL, Actions::new(DOWNLOAD, None)).unwrap();
        let button = one.action(0).unwrap();
        assert_eq!(
            button.x - one.body().x,
            one.body().x + one.body().width - button.x - button.width
        );
        assert_eq!(one.navigate(Some(0), true), None);
        assert_eq!(one.outer(), pair.outer());
    }

    #[test]
    fn clipped_tiles_keep_original_geometry_and_offer_only_whole_buttons() {
        let actions = Actions::new(DOWNLOAD, Some(OPEN));
        let narrow = Dimensions::new(3, SIZE);
        let layout = Layout::new(narrow, (2, -2), FULL, actions).unwrap();
        assert_eq!(layout.origin(), (2, -2));
        assert_eq!(layout.body_origin(), (3, -1));
        assert_eq!(layout.body().y, 0);
        assert_eq!(layout.action(0), None);
        assert_eq!(
            layout.action(1),
            Some(Rect {
                x: 3,
                y: 0,
                width: 1,
                height: 1,
            })
        );
        assert_eq!(layout.navigate(None, true), Some(1));
        let smallest = Layout::new(Dimensions::new(1, SIZE), (2, 0), FULL, actions).unwrap();
        assert!(smallest.action(0).is_some());
        assert!(smallest.action(1).is_some());
    }

    #[test]
    fn moving_from_rim_to_control_keeps_buttons_visible_and_preserves_capture() {
        let dimensions = Dimensions::new(SIZE.cols, SIZE);
        let layout =
            Layout::new(dimensions, (2, 1), FULL, Actions::new(DOWNLOAD, Some(OPEN))).unwrap();
        let hover = |x, y| Interaction {
            pointer: Some((x, y)),
            pressed: Some(0),
            ..Interaction::default()
        };
        assert!(!hover(1, 1).revealed(layout));
        assert!(hover(2, 1).revealed(layout));
        let download = layout.action(0).unwrap();
        let open = layout.action(1).unwrap();
        assert!(hover(download.x, download.y).revealed(layout));
        assert_eq!(
            hover(download.x, download.y).state(0, download),
            ButtonState::Pressed
        );
        assert_eq!(hover(open.x, open.y).state(1, open), ButtonState::Hover);
    }

    #[test]
    fn plain_paint_uses_rounded_glyphs_and_keeps_content_and_cursor() {
        let mut frame = crate::blank(SIZE);
        let origin = (2, 1);
        let dimensions = Dimensions::new(SIZE.cols, SIZE);
        let layout =
            Layout::new(dimensions, origin, FULL, Actions::new(DOWNLOAD, Some(OPEN))).unwrap();
        let mut chrome = Chrome::default();
        let ink = crate::default_style();
        let cursor = frame.cursor.clone();
        let body = layout.body();
        crate::text(&mut frame, body.x, body.y, "file", false);
        let background = ColorSource::Rgb([13; 3]);
        frame.rows[1].cells[2].style.background_source = background;
        chrome.paint(&mut frame, layout, &ink, &ink, Interaction::default(), None);
        assert_eq!(frame.rows[1].cells[2].text, "╭");
        assert_eq!(frame.rows[1].cells[2].style.background_source, background);
        assert_eq!(
            frame.rows[usize::from(body.y)].cells[usize::from(body.x)].text,
            "f"
        );
        let button = layout.action(1).unwrap();
        assert_eq!(
            frame.rows[usize::from(button.y)].cells[usize::from(button.x)].text,
            " "
        );
        chrome.paint(
            &mut frame,
            layout,
            &ink,
            &ink,
            Interaction {
                focused: Some(1),
                ..Interaction::default()
            },
            None,
        );
        let cell = &frame.rows[usize::from(button.y)].cells[usize::from(button.x)];
        assert_eq!(cell.text, "[");
        assert!(cell.style.inverse);
        assert_eq!(frame.cursor, cursor);
    }

    #[test]
    fn fancy_atlas_has_transparent_corners_and_uniform_solid_color() {
        let fill = [23, 42, 57];
        let style = Materials::new(fill, SIZE.cell_width, SIZE.cell_height).style();
        let cell = [SIZE.cell_width, SIZE.cell_height];
        let [width, height] = crate::decoration::atlas_size(style, cell).unwrap();
        let pixels = crate::decoration::rasterize(style, cell).unwrap();
        let center = ((height / 2 * width + width / 2) * 4) as usize;
        assert_eq!(pixels[3], 0);
        assert_eq!(&pixels[center..center + 4], &[23, 42, 57, 255]);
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
