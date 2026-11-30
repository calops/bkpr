//! Six-column, three-row tiles with shared buttons.
use crate::button::{self, Button, State as ButtonState};
use crate::decoration::{DecorationGeometry, DecorationKind, DecorationStyle};
use crate::graphics::SvgGraphics;
use crate::{Rect, window};
use bkpr_protocol::{Frame, Size, Style};

const MATERIAL_IDS: u32 = 64;
const WIDTH: u16 = 6;
const HEIGHT: u16 = 3;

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
    /// Reserve six columns and three rows, reducing the width if fewer
    /// columns are available.
    pub fn compact(available_width: u16) -> Self {
        Self {
            width: available_width.min(WIDTH),
            height: HEIGHT,
        }
    }
}

/// Trusted presentation for one action. The caller owns the action's behavior.
#[derive(Clone, Copy, Debug)]
pub struct Action {
    /// Readable, sanitized action name for text hints and keyboard interaction.
    pub name: &'static str,
    /// Sanitized icon with a Unicode width of one; a second cell is reserved if space permits.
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
    /// Position a compact tile at frame-local `(column, row)`, clipping
    /// without reflow. The row may start above zero. The clip must be within
    /// the frame to use the returned hit bounds directly.
    pub fn new(
        dimensions: Dimensions,
        origin: (u16, i32),
        clip: Rect,
        actions: Actions,
    ) -> Option<Self> {
        if dimensions.height != HEIGHT {
            return None;
        }
        let outer = clipped(origin, dimensions, clip)?;
        let icons = actions.0.map(|action| action.map(|action| action.icon));
        let width = dimensions.width;
        let paired = icons[1].is_some() && width >= 2;
        let inset = u16::from(width >= if paired { 4 } else { 3 });
        let available = width - 2 * inset;
        let slot = if paired {
            (available / 2).min(2)
        } else {
            available.min(2)
        };
        let gap = u16::from(paired && available > 2 * slot);
        let group = if paired { 2 * slot + gap } else { slot };
        let start = (width - group) / 2;
        let buttons = [
            middle_slot(origin, start, slot, outer),
            paired
                .then(|| middle_slot(origin, start + slot + gap, slot, outer))
                .flatten(),
        ];
        Some(Self {
            dimensions,
            origin,
            outer,
            buttons,
            icons,
        })
    }

    /// Visible tile footprint, including the rim.
    pub fn outer(self) -> Rect {
        self.outer
    }

    /// Unclipped origin of the full tile box for a graphical preview.
    /// The row can be negative; clip the placement, not the fitting box.
    pub fn body_origin(self) -> (u16, i32) {
        self.origin
    }

    /// Unclipped extent of the full tile box available to a graphical preview.
    pub fn body_dimensions(self) -> Dimensions {
        self.dimensions
    }

    fn icon_slot(self) -> Option<Rect> {
        let width = self.dimensions.width;
        let slot = width.min(2);
        middle_slot(self.origin, (width - slot) / 2, slot, self.outer)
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

fn middle_slot(origin: (u16, i32), column: u16, width: u16, clip: Rect) -> Option<Rect> {
    clipped(
        (origin.0.saturating_add(column), origin.1.saturating_add(1)),
        Dimensions { width, height: 1 },
        clip,
    )
    .filter(|rect| rect.width == width)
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
            || (layout.buttons.iter().any(Option::is_some)
                && self
                    .pointer
                    .is_some_and(|(x, y)| layout.outer.contains(x, y)))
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

/// Physical radius of a tile face's rounded corners.
pub fn corner_radius(cell_width: u32, cell_height: u32) -> u32 {
    (u64::from(cell_width.min(cell_height)) * 3 / 4) as u32
}

/// Physical margin between each edge of the tile's cell box and its drawn face.
/// Known cells at least two pixels wide and high leave a small visual gap
/// between adjacent tiles without reserving a transcript row.
pub fn face_inset(cell_width: u32, cell_height: u32) -> u32 {
    let cell = cell_width.min(cell_height);
    if cell < 2 { 0 } else { (cell / 5).max(1) }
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
            radius_px: corner_radius(cell_width, cell_height),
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
        let dimensions = layout.dimensions;
        let [width, height] = [dimensions.width, dimensions.height].map(i64::from);
        let inset = i64::from(face_inset(cw, ch));
        let outer = layout.outer;
        graphics.decorate_window_with_geometry(
            frame,
            outer,
            self.0,
            base,
            &[],
            DecorationGeometry {
                bounds_px: [
                    x * cw64 + inset,
                    y * ch64 + inset,
                    (x + width) * cw64 - inset,
                    (y + height) * ch64 - inset,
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

/// Retained tile painter. Share one across tiles.
#[derive(Default)]
pub struct Chrome {
    rim: Option<(Dimensions, Vec<window::TextLine>)>,
}

impl Chrome {
    /// Paint the tile and its revealed actions, or an optional sanitized idle
    /// icon. Its two-cell slot is centered when space permits and omitted when
    /// partially clipped. In a one-column tile the icon uses the only cell.
    ///
    /// A caller painting a scene preview supplies no idle icon. Reserve the
    /// whole tile footprint for this painter. It preserves backgrounds and
    /// does not own the cursor.
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        cells: &mut Frame,
        mut layout: Layout,
        border: &Style,
        button_ink: &Style,
        interaction: Interaction,
        mut fancy: Option<Fancy<'_>>,
        idle_icon: Option<&str>,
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
        self.paint_tile(cells, layout, border, graphical);
        if !interaction.revealed(layout) {
            if let Some((icon, slot)) = idle_icon.zip(layout.icon_slot()) {
                let tail = usize::from(slot.x + slot.width - 1);
                let row = usize::from(slot.y);
                if let Some(cell) = cells.rows.get(row).and_then(|row| row.cells.get(tail)) {
                    let background = cell.style.background;
                    let source = cell.style.background_source;
                    icon_button(icon, slot.width).paint_with_ink(
                        cells,
                        slot,
                        border,
                        ButtonState::Idle,
                        false,
                    );
                    let cell = &mut cells.rows[row].cells[tail];
                    cell.style.background = background;
                    cell.style.background_source = source;
                }
            }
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
            icon_button(icon, rect.width).paint(cells, rect, button_ink, state, graphical);
        }
    }

    fn paint_tile(&mut self, cells: &mut Frame, layout: Layout, border: &Style, graphical: bool) {
        let start = usize::from(layout.outer.x);
        let end = start + usize::from(layout.outer.width);
        for y in layout.outer.y..layout.outer.y + layout.outer.height {
            let Some(row) = cells
                .rows
                .get_mut(usize::from(y))
                .and_then(|row| row.cells.get_mut(start..end))
            else {
                continue;
            };
            for cell in row {
                let (background, source) = (cell.style.background, cell.style.background_source);
                cell.text.clear();
                cell.text.push(' ');
                cell.width = 1;
                cell.hyperlink = None;
                cell.style.clone_from(border);
                cell.style.background = background;
                cell.style.background_source = source;
            }
        }
        if graphical {
            return;
        }
        let dimensions = layout.dimensions;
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
                cell.text.clear();
                cell.text.push(glyph);
            }
        }
    }
}

fn icon_button(icon: &str, width: u16) -> Button<'_> {
    if width > 1 {
        Button::wide_icon(icon)
    } else {
        Button::new(icon)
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
        cell_width: 10,
        cell_height: 22,
    };
    const FULL: Rect = Rect {
        x: 0,
        y: 0,
        width: SIZE.cols,
        height: SIZE.rows,
    };

    const DIM: Dimensions = Dimensions {
        width: 6,
        height: 3,
    };

    #[test]
    fn six_by_three_tiles_shrink_only_when_the_viewport_is_narrower() {
        assert_eq!(Dimensions::compact(30), DIM);
        for width in 0..DIM.width {
            assert_eq!(Dimensions::compact(width), Dimensions { width, height: 3 });
        }
    }

    #[test]
    fn preview_fits_to_the_original_tile_before_clipping() {
        let actions = Actions::new(DOWNLOAD, None);
        let layout = Layout::new(DIM, (2, -1), FULL, actions).unwrap();
        assert_eq!(
            layout.outer(),
            Rect {
                x: 2,
                y: 0,
                width: 6,
                height: 2,
            }
        );
        assert_eq!(layout.body_origin(), (2, -1));
        assert_eq!(layout.body_dimensions(), DIM);
        assert!(Layout::new(DIM, (2, -3), FULL, actions).is_none());
    }

    #[test]
    fn controls_have_stable_centered_geometry_and_stop_at_the_tile_boundary() {
        let actions = Actions::new(DOWNLOAD, Some(OPEN));
        let pair = Layout::new(DIM, (2, 1), FULL, actions).unwrap();
        let download = pair.action(0).unwrap();
        let open = pair.action(1).unwrap();
        let cell = |x| Rect {
            x,
            y: 2,
            width: 2,
            height: 1,
        };
        assert_eq!(download, cell(3));
        assert_eq!(open, cell(5));
        assert_eq!(pair.navigate(Some(0), false), None);
        assert_eq!(pair.action_at(2, 2), None);
        assert_eq!(pair.action_at(open.x, open.y), Some(1));
        assert_eq!(
            actions.name(pair.navigate(Some(0), true).unwrap()),
            Some("Open")
        );
        assert_eq!(pair.navigate(Some(1), true), None);
        assert_eq!(pair.navigate(None, false), Some(1));
        let one = Layout::new(DIM, (2, 1), FULL, Actions::new(DOWNLOAD, None)).unwrap();
        assert_eq!(one.action(0), Some(cell(4)));
        assert_eq!(one.navigate(Some(0), true), None);
        assert_eq!(one.outer(), pair.outer());
    }

    #[test]
    fn narrow_tiles_keep_actions_separate_without_reflow() {
        let actions = Actions::new(DOWNLOAD, Some(OPEN));
        for width in 1..DIM.width {
            let dim = Dimensions::compact(width);
            let layout = Layout::new(dim, (2, 1), FULL, actions).unwrap();
            let primary = layout.action(0).unwrap();
            assert_eq!(primary.y, 2);
            assert_eq!(layout.action_at(primary.x, 2), Some(0));
            if width == 1 {
                assert_eq!(layout.action(1), None);
            } else {
                let secondary = layout.action(1).unwrap();
                assert_eq!(secondary.y, 2);
                assert!(primary.x + primary.width <= secondary.x);
                assert_eq!(layout.action_at(secondary.x, 2), Some(1));
            }
        }
    }

    #[test]
    fn clipped_tiles_neither_recenter_controls_nor_hit_invisible_cells() {
        let actions = Actions::new(DOWNLOAD, Some(OPEN));
        let clip = Rect {
            x: 4,
            width: FULL.width - 4,
            ..FULL
        };
        let layout = Layout::new(DIM, (2, -1), clip, actions).unwrap();
        assert_eq!(layout.action(0), None);
        assert_eq!(
            layout.action(1),
            Some(Rect {
                x: 5,
                y: 0,
                width: 2,
                height: 1,
            })
        );
        assert_eq!(layout.navigate(None, true), Some(1));
        let bottom_only = Layout::new(DIM, (2, -2), FULL, actions).unwrap();
        assert_eq!(bottom_only.navigate(None, true), None);
        let hover = Interaction {
            pointer: Some((2, 0)),
            ..Interaction::default()
        };
        assert!(!hover.revealed(bottom_only));
    }

    #[test]
    fn moving_from_rim_to_control_keeps_buttons_visible_and_preserves_capture() {
        let layout = Layout::new(DIM, (2, 1), FULL, Actions::new(DOWNLOAD, Some(OPEN))).unwrap();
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
    fn plain_paint_swaps_idle_icon_and_named_controls_without_leaking_cells() {
        let mut frame = crate::blank(SIZE);
        let actions = Actions::new(DOWNLOAD, Some(OPEN));
        let layout = Layout::new(DIM, (2, 1), FULL, actions).unwrap();
        let mut chrome = Chrome::default();
        let ink = crate::default_style();
        let cursor = frame.cursor.clone();
        let icon = "󰈔";
        let background = ColorSource::Rgb([13; 3]);
        frame.rows[1].cells[2].style.background_source = background;
        frame.rows[2].cells[5].style.background_source = background;
        chrome.paint(
            &mut frame,
            layout,
            &ink,
            &ink,
            Interaction::default(),
            None,
            Some(icon),
        );
        assert_eq!(frame.rows[1].cells[2].text, "╭");
        assert_eq!(frame.rows[1].cells[7].text, "╮");
        assert_eq!(frame.rows[3].cells[2].text, "╰");
        assert_eq!(frame.rows[3].cells[7].text, "╯");
        assert_eq!(frame.rows[1].cells[2].style.background_source, background);
        assert_eq!(frame.rows[2].cells[2].text, "│");
        assert_eq!(frame.rows[2].cells[4].text, icon);
        assert_eq!(frame.rows[2].cells[5].text, " ");
        assert_eq!(frame.rows[2].cells[5].style.background_source, background);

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
            Some(icon),
        );
        assert_eq!(frame.rows[2].cells[3].text, DOWNLOAD.icon);
        assert_eq!(frame.rows[2].cells[4].text, " ");
        let cell = &frame.rows[2].cells[5];
        assert_eq!(cell.text, OPEN.icon);
        assert!(cell.style.inverse);
        assert_eq!(
            actions.name(layout.navigate(None, false).unwrap()),
            Some("Open")
        );

        chrome.paint(
            &mut frame,
            layout,
            &ink,
            &ink,
            Interaction::default(),
            None,
            None,
        );
        assert_eq!(frame.rows[2].cells[2].text, "│");
        assert_eq!(frame.rows[2].cells[4].text, " ");
        assert_eq!(frame.rows[2].cells[7].text, "│");
        assert_eq!(frame.cursor, cursor);
    }

    #[test]
    fn plain_clip_omits_the_idle_icon_when_its_second_cell_is_not_visible() {
        let mut frame = crate::blank(SIZE);
        let origin = (2, -1);
        let clip = Rect { width: 5, ..FULL };
        let layout = Layout::new(DIM, origin, clip, Actions::new(DOWNLOAD, None)).unwrap();
        let ink = crate::default_style();
        Chrome::default().paint(
            &mut frame,
            layout,
            &ink,
            &ink,
            Interaction::default(),
            None,
            Some("󰈔"),
        );
        assert_eq!(frame.rows[0].cells[2].text, "│");
        assert_eq!(frame.rows[0].cells[4].text, " ");
        assert_eq!(frame.rows[1].cells[2].text, "╰");
        assert_eq!(frame.rows[1].cells[3].text, "─");
        assert_eq!(frame.rows[1].cells[5].text, " ");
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
