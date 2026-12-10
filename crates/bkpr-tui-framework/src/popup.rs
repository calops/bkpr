//! Bounded retained popup surfaces with one layout and automatic plain/graphical chrome.
use crate::decoration::{DecorationGeometry, DecorationStyle};
use crate::graphics::SvgGraphics;
use crate::{
    Rect, Role, RoleSpan, SurfaceContent, Theme, blank, caption_prefix, graphics_frame,
    metric_card, text, window,
};
use bkpr_protocol::{Frame, ImageKey, Size};

/// Shared outer, title and body geometry, including the complete graphical ownership clip.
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

    /// Natural height for a title, body rows and top/bottom chrome.
    pub fn height(rows: usize) -> u16 {
        rows.saturating_add(3).min(usize::from(u16::MAX)) as u16
    }

    fn inset(width: u16) -> u16 {
        if width >= 8 { 2 } else { 1 }
    }

    /// Place against the bottom of `area`; no text, hit region or shadow may escape it.
    /// Returns `None` when a complete title and one content row cannot fit.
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
    /// Returns `None` when fewer than three columns or four rows are available.
    pub fn new(outer: Rect) -> Option<Self> {
        if outer.width < 3 || outer.height < 4 {
            return None;
        }
        let inset = Self::inset(outer.width);
        let interior = Rect {
            x: outer.x.saturating_add(inset),
            y: outer.y.saturating_add(1),
            width: Self::body_width(outer.width),
            height: outer.height - 2,
        };
        let body = Rect {
            y: interior.y.saturating_add(1),
            height: interior.height - 1,
            ..interior
        };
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
    /// Content rectangle below the title, identical in both presentation modes.
    pub fn body(self) -> Rect {
        self.body
    }
    /// Title and content rectangle, excluding the chrome.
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
        let padding = cw.div_ceil(2).min(ch);
        let mx = i64::from(2 * cw - padding);
        let my = i64::from(ch - padding);
        let outer = layout.outer;
        self.graphics.decorate_window_with_geometry(
            frame,
            outer,
            style,
            1,
            &[layout.interior],
            DecorationGeometry {
                bounds_px: [
                    i64::from(outer.x) * i64::from(cw) + mx,
                    i64::from(outer.y) * i64::from(ch) + my,
                    (i64::from(outer.x) + i64::from(outer.width)) * i64::from(cw) - mx,
                    (i64::from(outer.y) + i64::from(outer.height)) * i64::from(ch) - my,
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

struct Painted {
    layout: Layout,
    revision: (u64, usize),
    theme: u64,
    material: Option<ImageKey>,
    title: String,
    trailing: String,
}

/// Retained popup text, chrome, graphical resources and content projection.
/// Callers own content revisions, focus, application actions and overlay ordering.
pub struct Popup {
    frame: Frame,
    effects: Frame,
    painted: Option<Painted>,
    graphical: bool,
}

impl Popup {
    /// Start with empty retained cells and no graphical resources.
    pub fn new(size: Size) -> Self {
        Self {
            frame: blank(size),
            effects: graphics_frame(size),
            painted: None,
            graphical: false,
        }
    }

    /// Paint trusted body rows and semantic spans only when content, layout, theme or material changes.
    /// Row and span coordinates are relative to the body, not the outer popup.
    pub fn text(
        &mut self,
        context: &RenderContext<'_>,
        layout: Layout,
        title: &str,
        revision: u64,
        rows: &[String],
        roles: &[RoleSpan],
    ) {
        self.paint(
            context,
            layout,
            title,
            "",
            (revision, 0),
            |frame, area, theme| {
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
            },
        );
    }

    /// Paint a generic metric viewport through the same popup frame and skin as text bodies.
    pub fn metrics<'r>(
        &mut self,
        context: &RenderContext<'_>,
        layout: metric_card::Layout,
        title: &str,
        revision: u64,
        rows: impl IntoIterator<Item = metric_card::Row<'r>>,
    ) {
        let layout = layout.local();
        self.paint(
            context,
            layout.popup(),
            title,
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
        title: &str,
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
        self.effects.size = size;
        self.effects.images.clear();
        self.effects.placements.clear();
        self.graphical = context.place(&mut self.effects, layout);
        let material = if self.graphical {
            context
                .material
                .and_then(|style| context.graphics.decoration_key(style))
        } else {
            None
        };
        let unchanged = self.painted.as_ref().is_some_and(|old| {
            old.layout == layout
                && old.revision == revision
                && old.theme == context.theme.revision()
                && old.material == material
                && old.title == title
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
        if !self.graphical {
            for (rect, text, _) in window::PopupRim::Outline.rows(size, "") {
                label(&mut self.frame, theme, rect, &text, Role::Border);
            }
        }
        let header = Rect {
            height: 1,
            ..layout.interior
        };
        let reserve = u16::from(!trailing.is_empty());
        label(
            &mut self.frame,
            theme,
            Rect {
                width: header
                    .width
                    .saturating_sub(reserve + u16::from(reserve > 0)),
                ..header
            },
            title,
            Role::Title,
        );
        if reserve > 0 {
            label(
                &mut self.frame,
                theme,
                Rect {
                    x: header.x + header.width - 1,
                    width: 1,
                    ..header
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
            title: title.into(),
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
    /// Project only the shared interior over rounded chrome, or the complete Unicode fallback.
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
