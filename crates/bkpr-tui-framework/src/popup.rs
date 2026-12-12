//! Bounded retained popup surfaces with one layout and automatic plain/graphical chrome.
use crate::decoration::{DecorationGeometry, DecorationStyle};
use crate::graphics::SvgGraphics;
use crate::window::{self, Border, PopupRim};
use crate::{
    Rect, Role, RoleSpan, SurfaceContent, Theme, blank, caption_prefix, graphics_frame,
    metric_card, text,
};
use bkpr_protocol::{ColorSource, Frame, ImageKey, Size};

/// Shared untitled body geometry, including the complete graphical ownership clip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    outer: Rect,
    interior: Rect,
    body: Rect,
}

impl Layout {
    /// Number of columns available to content inside a popup of `width` columns.
    pub fn body_width(width: u16) -> u16 {
        width.saturating_sub(2 * Self::inset(width))
    }

    /// Natural height for body rows and the two framing rows.
    pub fn height(rows: usize) -> u16 {
        rows.saturating_add(2).min(usize::from(u16::MAX)) as u16
    }

    fn inset(width: u16) -> u16 {
        if width >= 8 { 2 } else { 1 }
    }

    /// Place against the bottom of `area`; no text, hit region or shadow may escape it.
    /// Returns `None` when a complete body row and frame cannot fit.
    pub fn bottom(area: Rect, width: u16, max_height: u16, rows: usize) -> Option<Self> {
        if rows == 0 {
            return None;
        }
        let width = width.min(area.width);
        let height = Self::height(rows).min(max_height).min(area.height);
        Self::new(Rect {
            x: area.x,
            y: area.y.saturating_add(area.height - height),
            width,
            height,
        })
    }

    /// Derive the same content and hit geometry from an already bounded footprint.
    /// Returns `None` when fewer than four columns or three rows are available.
    pub fn new(outer: Rect) -> Option<Self> {
        if outer.width < 4 || outer.height < 3 {
            return None;
        }
        let inset = Self::inset(outer.width);
        let interior = Rect {
            x: outer.x.saturating_add(inset),
            y: outer.y.saturating_add(1),
            width: Self::body_width(outer.width),
            height: outer.height - 2,
        };
        let body = interior;
        Some(Self {
            outer,
            interior,
            body,
        })
    }

    /// Complete bounded footprint, including chrome and its shadow.
    pub fn outer(self) -> Rect {
        self.outer
    }
    /// Untitled content rectangle, identical in both presentation modes.
    pub fn body(self) -> Rect {
        self.body
    }
    /// Content rectangle excluding the surrounding frame.
    pub fn interior(self) -> Rect {
        self.interior
    }
    /// Translate the layout into its own surface coordinates.
    pub fn local(self) -> Self {
        Self::new(Rect {
            x: 0,
            y: 0,
            ..self.outer
        })
        .expect("translated popup retains its extent")
    }
    /// Pointer placement shares the complete footprint and the painted interior.
    pub fn placement(self) -> crate::overlay::Placement {
        crate::overlay::Placement {
            outer: self.outer,
            content: self.interior,
        }
    }
}

/// Attached-frontend theme, cell metrics and prepared popup material.
/// The graphics context owns the active presentation preference and capability evidence.
pub struct RenderContext<'a> {
    theme: &'a Theme,
    graphics: &'a SvgGraphics,
    size: Size,
    material: Option<DecorationStyle>,
}

impl<'a> RenderContext<'a> {
    /// Use a prepared popup material matching this theme's surface, not a mode-specific caller frame.
    pub fn new(
        theme: &'a Theme,
        graphics: &'a SvgGraphics,
        size: Size,
        material: Option<DecorationStyle>,
    ) -> Self {
        Self {
            theme,
            graphics,
            size,
            material,
        }
    }

    fn place(&self, frame: &mut Frame, layout: Layout) -> bool {
        let Some(style) = self
            .material
            .filter(|_| self.graphics.is_enabled() && layout.outer.width >= 8)
        else {
            return false;
        };
        let [cw, ch] = [frame.size.cell_width, frame.size.cell_height];
        if !(2..=512).contains(&cw) || !(2..=512).contains(&ch) {
            return false;
        }
        let outer = layout.outer;
        let body = layout.body;
        // The text box owns whole cells; the rounded face extends only a
        // half cell's width beyond it, even above and below tall cells.
        let padding = i64::from(cw.div_ceil(2).min(ch));
        let placed = self.graphics.decorate_window_with_geometry(
            frame,
            outer,
            style,
            1,
            &[body],
            DecorationGeometry {
                bounds_px: [
                    i64::from(body.x) * i64::from(cw) - padding,
                    i64::from(body.y) * i64::from(ch) - padding,
                    (i64::from(body.x) + i64::from(body.width)) * i64::from(cw) + padding,
                    (i64::from(body.y) + i64::from(body.height)) * i64::from(ch) + padding,
                ],
                clip_px: [
                    u32::from(outer.x) * cw,
                    u32::from(outer.y) * ch,
                    (u32::from(outer.x) + u32::from(outer.width)) * cw,
                    (u32::from(outer.y) + u32::from(outer.height)) * ch,
                ],
            },
        );
        if placed {
            for placement in &mut frame.placements {
                placement.layer = bkpr_protocol::ImageLayer::BelowText;
            }
        }
        placed
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct EffectsKey {
    layout: Layout,
    size: Size,
    style: Option<DecorationStyle>,
    material: Option<ImageKey>,
    enabled: bool,
}

struct Painted {
    layout: Layout,
    revision: (u64, usize),
    theme: u64,
    material: Option<ImageKey>,
    trailing: String,
}

/// Retained popup text, chrome, graphical resources and content projection.
/// Callers own content revisions, focus, application actions and overlay ordering.
pub struct Popup {
    frame: Frame,
    effects: Frame,
    painted: Option<Painted>,
    effects_key: Option<EffectsKey>,
    graphical: bool,
}

impl Popup {
    /// Start with empty retained cells and no graphical resources.
    pub fn new(size: Size) -> Self {
        Self {
            frame: blank(size),
            effects: graphics_frame(size),
            painted: None,
            effects_key: None,
            graphical: false,
        }
    }

    /// Paint trusted body rows and semantic spans only when content, layout, theme or material changes.
    /// Row and span coordinates are relative to the body, not the outer popup.
    pub fn text(
        &mut self,
        context: &RenderContext<'_>,
        layout: Layout,
        revision: u64,
        rows: &[String],
        roles: &[RoleSpan],
    ) {
        self.paint(context, layout, "", (revision, 0), |frame, area, theme| {
            for (index, row) in rows.iter().take(usize::from(area.height)).enumerate() {
                label(
                    frame,
                    theme,
                    Rect {
                        y: area.y + index as u16,
                        height: 1,
                        ..area
                    },
                    row,
                    Role::Base,
                );
            }
            for span in roles {
                let rect = span.rect;
                if rect.y >= area.height || rect.x >= area.width {
                    continue;
                }
                style(
                    frame,
                    Rect {
                        x: area.x + rect.x,
                        y: area.y + rect.y,
                        width: rect.width.min(area.width - rect.x),
                        height: rect.height.min(area.height - rect.y),
                    },
                    theme,
                    span.role,
                );
            }
        });
    }

    /// Paint a generic metric viewport through the same popup frame and skin as text bodies.
    pub fn metrics<'r, I>(
        &mut self,
        context: &RenderContext<'_>,
        layout: metric_card::Layout,
        revision: u64,
        rows: I,
    ) where
        I: IntoIterator<Item = metric_card::Row<'r>>,
        I::IntoIter: Clone,
    {
        let layout = layout.local();
        self.paint(
            context,
            layout.popup(),
            layout.indicator(),
            (revision, layout.visible().start),
            |frame, _, theme| {
                metric_card::paint(frame, theme, layout, rows);
            },
        );
    }

    fn paint(
        &mut self,
        context: &RenderContext<'_>,
        layout: Layout,
        trailing: &str,
        revision: (u64, usize),
        paint: impl FnOnce(&mut Frame, Rect, &Theme),
    ) {
        let layout = layout.local();
        let size = layout.outer.size(context.size);
        if self.frame.size != size {
            self.frame = blank(size);
            self.painted = None;
        }
        let ready_material = context
            .material
            .and_then(|style| context.graphics.decoration_key(style));
        let effects_key = EffectsKey {
            layout,
            size,
            style: context.material,
            material: ready_material,
            enabled: context.graphics.is_enabled(),
        };
        if self.effects_key != Some(effects_key) {
            self.effects.size = size;
            self.effects.images.clear();
            self.effects.placements.clear();
            self.graphical = context.place(&mut self.effects, layout);
            self.effects_key = Some(effects_key);
        }
        let material = self.graphical.then_some(ready_material).flatten();
        let unchanged = self.painted.as_ref().is_some_and(|old| {
            old.layout == layout
                && old.revision == revision
                && old.theme == context.theme.revision()
                && old.material == material
                && old.trailing == trailing
        });
        if unchanged {
            return;
        }
        let theme = context.theme;
        let (foreground, background) = theme.defaults();
        self.frame.foreground = foreground;
        self.frame.background = background;
        self.frame.palette.clear();
        self.frame.cursor.visible = false;
        for cell in self.frame.rows.iter_mut().flat_map(|row| &mut row.cells) {
            cell.text.clear();
            cell.text.push(' ');
            cell.width = 1;
            cell.hyperlink = None;
            cell.style.clone_from(theme.style(Role::Panel));
        }
        if !self.graphical
            && PopupRim::between(
                theme.background(Role::Panel, false),
                ColorSource::Rgb(background),
            ) == PopupRim::Outline
        {
            for (area, row, _) in window::border_rows(size, "", Border::Rounded) {
                text(&mut self.frame, area.x, area.y, &row, false);
                style(&mut self.frame, area, theme, Role::Border);
            }
        }
        if !trailing.is_empty() {
            label(
                &mut self.frame,
                theme,
                Rect {
                    x: layout.body.x + layout.body.width - 1,
                    y: layout.body.y + layout.body.height,
                    width: 1,
                    height: 1,
                },
                trailing,
                Role::Muted,
            );
        }
        paint(&mut self.frame, layout.body, theme);
        self.painted = Some(Painted {
            layout,
            revision,
            theme: theme.revision(),
            material,
            trailing: trailing.into(),
        });
    }

    /// Retained local cell frame for the existing scene compositor.
    pub fn frame(&self) -> &Frame {
        &self.frame
    }
    /// Local graphical frame, clipped to the same popup footprint.
    pub fn effects(&self) -> &Frame {
        &self.effects
    }
    /// Project the rounded face's text or the complete plain fallback.
    pub fn content(&self) -> SurfaceContent<'_> {
        if self.graphical {
            SurfaceContent::CellsClipped(
                self.painted
                    .as_ref()
                    .expect("painted graphical popup")
                    .layout
                    .interior,
            )
        } else {
            SurfaceContent::All
        }
    }
}

fn label(frame: &mut Frame, theme: &Theme, area: Rect, value: &str, role: Role) {
    let (value, width) = caption_prefix(value, area.width);
    if width == 0 {
        return;
    }
    text(frame, area.x, area.y, value, false);
    style(
        frame,
        Rect {
            width,
            height: 1,
            ..area
        },
        theme,
        role,
    );
}

fn style(frame: &mut Frame, area: Rect, theme: &Theme, role: Role) {
    let fill = theme.style(Role::Panel);
    for row in frame
        .rows
        .iter_mut()
        .skip(usize::from(area.y))
        .take(usize::from(area.height))
    {
        for cell in row
            .cells
            .iter_mut()
            .skip(usize::from(area.x))
            .take(usize::from(area.width))
        {
            cell.style.clone_from(theme.style(role));
            cell.style.background = fill.background;
            cell.style.background_source = fill.background_source;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_reserves_the_original_gutters_around_its_text() {
        let area = Rect {
            x: 4,
            y: 3,
            width: 38,
            height: 20,
        };
        let layout = Layout::bottom(area, area.width, area.height, 3).unwrap();
        assert_eq!(
            layout.body(),
            Rect {
                x: 6,
                y: 19,
                width: 34,
                height: 3,
            }
        );
        assert_eq!(layout.outer().y + layout.outer().height, 23);
        assert_eq!(layout.placement().content, layout.body());
    }

    #[test]
    fn complete_popup_footprints_stay_inside_narrow_sidebar_bounds() {
        for width in 0..50 {
            for height in 0..40 {
                let area = Rect {
                    x: 3,
                    y: 2,
                    width,
                    height,
                };
                if let Some(layout) = Layout::bottom(area, 80, 50, 64) {
                    let outer = layout.outer();
                    assert!(outer.x >= area.x && outer.y >= area.y);
                    assert!(outer.x + outer.width <= area.x + area.width);
                    assert!(outer.y + outer.height <= area.y + area.height);
                    assert!(layout.body().width > 0 && layout.body().height > 0);
                    assert_eq!(layout.local().body().width, layout.body().width);
                }
            }
        }
    }
}
