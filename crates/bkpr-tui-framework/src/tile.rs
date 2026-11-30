//! Rounded cards with a stable preview column, header and stacked actions.
use crate::button::{self, Button, State as ButtonState};
use crate::decoration::{DecorationGeometry, DecorationKind, DecorationStyle};
use crate::graphics::SvgGraphics;
use crate::{Rect, window};
use bkpr_protocol::{Frame, Style};

const MATERIAL_IDS: u32 = 64;
const PREVIEW_COLUMNS: u16 = 6;
const PREVIEW_GAP: u16 = 1;
const CONTENT_ROWS: u16 = 3;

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

    /// Unclipped preview fitting box, if requested and space permits.
    /// Align it to this origin even while scrolling; clip the resulting image to the viewport.
    pub fn preview(self) -> Option<((u16, i32), Dimensions)> {
        if self.preview_width == 0 {
            return None;
        }
        let preview_offset = self.content_offset - self.preview_width - PREVIEW_GAP;
        Some((
            (
                self.origin.0.saturating_add(preview_offset),
                self.text_origin().1,
            ),
            Dimensions {
                width: self.preview_width,
                height: CONTENT_ROWS,
            },
        ))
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

    /// Enabled action index under this point, regardless of hover state.
    pub fn action_at(self, x: u16, y: u16) -> Option<usize> {
        (0..self.actions.items.len())
            .find(|&index| self.action(index).is_some_and(|rect| rect.contains(x, y)))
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

/// The physical inset at each vertical edge of a fancy card.
/// A graphical preview can use this margin without changing its cell layout.
pub fn vertical_inset(cell_width: u32, cell_height: u32) -> u32 {
    cell_width.min(cell_height) / 5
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
        let [cw, ch] = [frame.size.cell_width, frame.size.cell_height];
        if !graphics.is_enabled() || !(2..=512).contains(&cw) || !(2..=512).contains(&ch) {
            return false;
        }
        let (x, y) = layout.origin;
        let [x, y, cw64, ch64] = [i64::from(x), i64::from(y), i64::from(cw), i64::from(ch)];
        let dimensions = layout.dimensions;
        let [width, height] = [dimensions.width, dimensions.height].map(i64::from);
        let seam = i64::from(vertical_inset(cw, ch));
        let outer = layout.outer;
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

/// Paints a card and its shared controls into the ordinary scene frames.
#[derive(Default)]
pub struct Chrome;

impl Chrome {
    /// Paint the side caps and fill after caller content, then paint revealed controls.
    /// The caller reserves the entire card footprint and supplies the plain fill in
    /// `border.background` and its source. Side cells keep the row's original
    /// backdrop, which also backs fancy content so the pixel inset stays visible.
    /// Content outside revealed controls and the cursor stay intact.
    pub fn paint(
        &self,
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
        layout.outer = outer;
        let buttons = if interaction.revealed(layout) {
            [0, 1].map(|index| {
                let (action, rect) = layout.button(index)?;
                Some((action, rect, interaction.state(index, rect, action.enabled)))
            })
        } else {
            [None; 2]
        };
        let graphical = fancy
            .as_mut()
            .is_some_and(|fancy| fancy.effects.size == cells.size && fancy.place(layout, &buttons));
        Self::paint_face(cells, layout, border, graphical);
        for (action, rect, state) in buttons.into_iter().flatten() {
            action
                .button()
                .paint(cells, rect, button_ink, state, graphical);
        }
    }

    fn paint_face(cells: &mut Frame, layout: Layout, border: &Style, graphical: bool) {
        let outer = layout.outer;
        let start = usize::from(outer.x);
        let end = start + usize::from(outer.width);
        let has_rim = layout.dimensions.width >= 3;
        let last_x = layout.dimensions.width - 1;
        let last_y = i32::from(Dimensions::HEIGHT - 1);
        let (tl, tr, bl, br) = window::Border::Rounded.corners();
        let left = usize::from(layout.origin.0);
        let right = left + usize::from(last_x);
        let backdrop = if start > left && end == right + 1 {
            right
        } else {
            left
        };
        for y in outer.y..outer.y + outer.height {
            let Some(row) = cells.rows.get_mut(usize::from(y)) else {
                continue;
            };
            let (background, source) = if graphical && has_rim {
                let Some(cell) = row.cells.get(backdrop) else {
                    continue;
                };
                (cell.style.background, cell.style.background_source)
            } else {
                (border.background, border.background_source)
            };
            let Some(row) = row.cells.get_mut(start..end) else {
                continue;
            };
            let local_y = i32::from(y) - layout.origin.1;
            for (x, cell) in (outer.x..outer.x + outer.width).zip(row) {
                let local_x = x - layout.origin.0;
                let rim = if has_rim {
                    match (local_y, local_x) {
                        (0, 0) => Some(tl),
                        (0, x) if x == last_x => Some(tr),
                        (y, 0) if y == last_y => Some(bl),
                        (y, x) if y == last_y && x == last_x => Some(br),
                        (_, x) if x == 0 || x == last_x => Some('│'),
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some(glyph) = rim {
                    let glyph = if graphical { ' ' } else { glyph };
                    cell.text.clear();
                    cell.text.push(glyph);
                    cell.width = 1;
                    cell.hyperlink = None;
                    if !graphical {
                        let (background, source) =
                            (cell.style.background, cell.style.background_source);
                        cell.style.clone_from(border);
                        cell.style.background = background;
                        cell.style.background_source = source;
                    }
                } else if has_rim {
                    cell.style.background = background;
                    cell.style.background_source = source;
                }
            }
        }
    }
}

impl Fancy<'_> {
    fn place(
        &mut self,
        layout: Layout,
        buttons: &[Option<(Action, Rect, ButtonState)>; 2],
    ) -> bool {
        if self.base.checked_add(PLACEMENT_IDS - 1).is_none() {
            return false;
        }
        let images = self.effects.images.len();
        let placements = self.effects.placements.len();
        if !self
            .tile
            .place(self.graphics, self.effects, layout, self.base)
        {
            return false;
        }
        for (index, button) in buttons.iter().enumerate() {
            let Some((_, rect, state)) = *button else {
                continue;
            };
            if !self.buttons.place(
                self.graphics,
                self.effects,
                rect,
                state,
                self.base + MATERIAL_IDS * (index as u32 + 1),
            ) {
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
    use bkpr_protocol::{ColorSource, Size};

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
        let ((px, py), preview) = card.preview().unwrap();
        let head = card.text_row(0).unwrap();
        let download = card.action(0).unwrap();
        let open = card.action(1).unwrap();
        assert_eq!(outer.height, 3);
        assert_eq!((px, py, preview.width, preview.height), (3, 1, 6, 3));
        assert_eq!(head.x, px + preview.width + 1);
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
        assert_eq!(card.action_at(px, open.y), None);
        assert_eq!(card.action_at(open.x, open.y), Some(1));
        assert_eq!(card.navigate(None, false), Some(1));
        assert_eq!(card.navigate(Some(1), true), None);
    }

    #[test]
    fn clipping_keeps_fitting_box_and_only_admits_complete_buttons() {
        let actions = Actions::new(DOWNLOAD, Some(OPEN));
        let top = card(actions, (2, -2), FULL, true);
        assert_eq!(top.preview().unwrap().0, (3, -2));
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
            assert!(layout.preview().is_none());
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
        let (preview, _) = layout.preview().unwrap();
        let border = Style {
            background: [23, 42, 57],
            background_source: ColorSource::Rgb([23, 42, 57]),
            ..crate::default_style()
        };
        let ink = crate::default_style();
        let mut frame = crate::blank(SIZE);
        crate::text(&mut frame, header.x, header.y, "界.png", false);
        crate::text(&mut frame, details.x, details.y, "image/png", false);
        crate::text(&mut frame, 1, 1, "X", false);
        let cursor = frame.cursor.clone();
        Chrome.paint(
            &mut frame,
            layout,
            &border,
            &ink,
            Interaction::default(),
            None,
        );
        assert_eq!(frame.rows[1].cells[2].text, "╭");
        assert_eq!(frame.rows[2].cells[2].text, "│");
        assert_eq!(frame.rows[3].cells[2].text, "╰");
        let cell =
            |frame: &Frame, rect: Rect| frame.rows[rect.y as usize].cells[rect.x as usize].clone();
        let title = cell(&frame, header);
        assert_eq!(title.text, "界");
        assert_eq!(title.width, 2);
        assert_eq!(title.style.background_source, border.background_source);
        assert_eq!(cell(&frame, details).text, "i");
        assert_eq!(frame.rows[1].cells[1].text, "X");

        let hover = Interaction {
            pointer: Some((preview.0, preview.1 as u16)),
            ..Interaction::default()
        };
        assert!(hover.revealed(layout));
        Chrome.paint(&mut frame, layout, &border, &ink, hover, None);
        assert_eq!(cell(&frame, header), title);
        let cells = |rect: Rect| {
            let start = usize::from(rect.x);
            &frame.rows[usize::from(rect.y)].cells[start..start + usize::from(rect.width)]
        };
        let primary_cells = cells(details);
        let secondary_cells = cells(disabled);
        assert_eq!(primary_cells[1].text, DOWNLOAD.icon);
        assert!(primary_cells.iter().any(|cell| cell.text == "D"));
        assert!(secondary_cells.iter().any(|cell| cell.text == OPEN.icon));
        assert!(
            secondary_cells
                .iter()
                .any(|cell| cell.text == "O" && cell.style.faint)
        );
        assert!(layout.action_at(disabled.x, disabled.y).is_none());
        assert_eq!(layout.navigate(None, false), Some(0));
        assert_eq!(layout.navigate(Some(0), true), None);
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
