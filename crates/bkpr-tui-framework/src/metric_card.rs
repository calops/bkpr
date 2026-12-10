//! Scrollable, variable-height metric cards with caller-owned labels and semantic ink.
use crate::{Rect, Role, Theme, caption_prefix, text, text_width};
use bkpr_protocol::{ColorSource, Frame};

/// One sanitized display row; no provider, account or measurement policy lives here.
#[derive(Clone, Copy, Debug)]
pub enum Row<'a> {
    /// A left caption and a right-aligned value. Values take priority when space is narrow.
    Text {
        /// Trusted single-line caption.
        label: &'a str,
        /// Trusted single-line value.
        value: &'a str,
        /// Caller-selected semantic ink.
        role: Role,
    },
    /// A bounded fractional gauge followed by an optional right-aligned caption.
    Gauge {
        /// Filled fraction; finite values are clamped to 0..=1, nonfinite values show no bar.
        fraction: f64,
        /// Trusted single-line caption, such as a reset time.
        label: &'a str,
        /// Caller-selected semantic ink for the filled portion and caption.
        role: Role,
    },
}

/// Navigation intent shared by keyboard and pointer callers.
#[derive(Clone, Copy, Debug)]
pub enum Scroll {
    /// Move by signed display rows.
    Rows(isize),
    /// Move by signed viewport pages.
    Pages(isize),
    /// Reveal the first display row.
    First,
    /// Reveal the last display row.
    Last,
}

/// Retained display-row offset, independent of application focus or authority.
#[derive(Clone, Copy, Debug, Default)]
pub struct Viewport {
    offset: usize,
}

impl Viewport {
    /// Apply navigation against the currently painted geometry.
    pub fn scroll(&mut self, intent: Scroll, layout: Layout) {
        let max = layout.total.saturating_sub(usize::from(layout.body.height));
        self.offset = match intent {
            Scroll::Rows(rows) => layout.offset.saturating_add_signed(rows),
            Scroll::Pages(pages) => layout
                .offset
                .saturating_add_signed(pages.saturating_mul(layout.body.height as isize)),
            Scroll::First => 0,
            Scroll::Last => max,
        }
        .min(max);
    }
}

/// One clipped footprint used by text, graphical faces, scrolling and hit testing.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    outer: Rect,
    body: Rect,
    offset: usize,
    total: usize,
}

impl Layout {
    /// Bottom-align within `area`, bounded by `max_height` and the content's natural height.
    /// Return `None` when no content or no complete title/content/padding footprint fits.
    pub fn bottom(area: Rect, max_height: u16, total: usize, viewport: Viewport) -> Option<Self> {
        let height = total.saturating_add(2).min(usize::from(u16::MAX)) as u16;
        let height = height.min(area.height).min(max_height);
        if total == 0 || area.width < 3 || height < 3 {
            return None;
        }
        let outer = Rect {
            y: area.y.saturating_add(area.height - height),
            height,
            ..area
        };
        let body = Rect {
            x: outer.x.saturating_add(1),
            y: outer.y.saturating_add(1),
            width: outer.width - 2,
            height: height - 2,
        };
        Some(Self {
            outer,
            body,
            offset: viewport
                .offset
                .min(total.saturating_sub(usize::from(body.height))),
            total,
        })
    }

    /// Complete face and pointer footprint, identical in both presentation modes.
    pub fn outer(self) -> Rect {
        self.outer
    }

    /// Display-row range currently visible within the content viewport.
    pub fn visible(self) -> std::ops::Range<usize> {
        self.offset..(self.offset + usize::from(self.body.height)).min(self.total)
    }
}

pub(crate) fn paint<'a>(
    cells: &mut Frame,
    theme: &Theme,
    layout: Layout,
    title: &str,
    rows: impl IntoIterator<Item = Row<'a>>,
    background: ([u8; 3], ColorSource),
) {
    let (foreground, backdrop) = theme.defaults();
    cells.foreground = foreground;
    cells.background = backdrop;
    cells.palette.clear();
    cells.cursor.visible = false;
    let outer = layout.outer;
    for y in outer.y..outer.y.saturating_add(outer.height).min(cells.size.rows) {
        for x in outer.x..outer.x.saturating_add(outer.width).min(cells.size.cols) {
            let cell = &mut cells.rows[usize::from(y)].cells[usize::from(x)];
            cell.text.clear();
            cell.text.push(' ');
            cell.width = 1;
            cell.hyperlink = None;
            cell.style.clone_from(theme.style(Role::Base));
            cell.style.background = background.0;
            cell.style.background_source = background.1;
        }
    }
    let header = Rect {
        y: outer.y,
        height: 1,
        ..layout.body
    };
    let before = layout.offset > 0;
    let after = layout.visible().end < layout.total;
    label(cells, theme, header, title, Role::Title, 2);
    let indicator = match (before, after) {
        (true, true) => "↕",
        (true, false) => "↑",
        (false, true) => "↓",
        _ => "",
    };
    let right = header.x.saturating_add(header.width.saturating_sub(1));
    label(
        cells,
        theme,
        Rect {
            x: right,
            width: 1,
            ..header
        },
        indicator,
        Role::Muted,
        0,
    );
    for (index, row) in rows
        .into_iter()
        .skip(layout.offset)
        .take(usize::from(layout.body.height))
        .enumerate()
    {
        let bounds = Rect {
            y: layout.body.y + index as u16,
            height: 1,
            ..layout.body
        };
        match row {
            Row::Text {
                label: caption,
                value,
                role,
            } => {
                let (_, width) = caption_prefix(value, bounds.width);
                let value_bounds = Rect {
                    x: bounds.x + bounds.width - width,
                    width,
                    ..bounds
                };
                label(cells, theme, value_bounds, value, role, 0);
                label(
                    cells,
                    theme,
                    bounds,
                    caption,
                    role,
                    width.saturating_add(u16::from(width > 0)),
                );
            }
            Row::Gauge {
                fraction,
                label: caption,
                role,
            } => {
                let caption_width =
                    text_width(caption).min(usize::from(bounds.width.saturating_sub(4))) as u16;
                let gauge_width = bounds
                    .width
                    .saturating_sub(caption_width + u16::from(caption_width > 0));
                if fraction.is_finite() {
                    let filled = (fraction.clamp(0.0, 1.0) * f64::from(gauge_width)).round() as u16;
                    for x in 0..gauge_width {
                        label(
                            cells,
                            theme,
                            Rect {
                                x: bounds.x + x,
                                width: 1,
                                ..bounds
                            },
                            if x < filled { "━" } else { "─" },
                            if x < filled { role } else { Role::Muted },
                            0,
                        );
                    }
                }
                label(
                    cells,
                    theme,
                    Rect {
                        x: bounds.x + bounds.width - caption_width,
                        width: caption_width,
                        ..bounds
                    },
                    caption,
                    role,
                    0,
                );
            }
        }
    }
}

fn label(cells: &mut Frame, theme: &Theme, bounds: Rect, value: &str, role: Role, reserve: u16) {
    let budget = bounds
        .width
        .saturating_sub(reserve)
        .min(cells.size.cols.saturating_sub(bounds.x));
    let (value, width) = caption_prefix(value, budget);
    if bounds.y >= cells.size.rows || width == 0 {
        return;
    }
    let background = {
        let style = &cells.rows[usize::from(bounds.y)].cells[usize::from(bounds.x)].style;
        (style.background, style.background_source)
    };
    text(cells, bounds.x, bounds.y, value, false);
    for cell in &mut cells.rows[usize::from(bounds.y)].cells
        [usize::from(bounds.x)..usize::from(bounds.x + width)]
    {
        cell.style.clone_from(theme.style(role));
        cell.style.background = background.0;
        cell.style.background_source = background.1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrolling_reaches_every_row_and_clamps_after_content_shrinks() {
        let area = Rect {
            x: 0,
            y: 2,
            width: 24,
            height: 20,
        };
        let mut viewport = Viewport::default();
        let layout = Layout::bottom(area, 7, 40, viewport).unwrap();
        assert_eq!(layout.outer().y, 15);
        assert_eq!(layout.visible(), 0..5);
        viewport.scroll(Scroll::Last, layout);
        let layout = Layout::bottom(area, 7, 40, viewport).unwrap();
        assert_eq!(layout.visible(), 35..40);
        viewport.scroll(Scroll::Pages(-1), layout);
        assert_eq!(
            Layout::bottom(area, 7, 40, viewport).unwrap().visible(),
            30..35
        );
        assert_eq!(
            Layout::bottom(area, 7, 2, viewport).unwrap().visible(),
            0..2
        );
    }

    #[test]
    fn narrow_cards_keep_values_and_whole_graphemes_inside_the_viewport() {
        let size = bkpr_protocol::Size {
            cols: 12,
            rows: 4,
            cell_width: 10,
            cell_height: 20,
        };
        let mut frame = crate::blank(size);
        let layout = Layout::bottom(
            Rect {
                x: 0,
                y: 0,
                width: 12,
                height: 4,
            },
            4,
            2,
            Viewport::default(),
        )
        .unwrap();
        let theme = Theme::default();
        paint(
            &mut frame,
            &theme,
            layout,
            "Metrics",
            [
                Row::Text {
                    label: "👩‍💻 model",
                    value: "25% left",
                    role: Role::Base,
                },
                Row::Gauge {
                    fraction: f64::NAN,
                    label: "Unknown",
                    role: Role::Muted,
                },
            ],
            ([9; 3], ColorSource::Rgb([9; 3])),
        );
        let row: String = frame.rows[1]
            .cells
            .iter()
            .map(|cell| cell.text.as_str())
            .collect();
        assert!(row.contains("25% left"));
        assert!(
            frame.rows[1]
                .cells
                .iter()
                .all(|cell| cell.style.background_source == ColorSource::Rgb([9; 3]))
        );
        assert!(!row.contains('👩'));
        assert!(
            !frame.rows[2]
                .cells
                .iter()
                .any(|cell| matches!(cell.text.as_str(), "━" | "─"))
        );
        assert!(!frame.cursor.visible);
    }
}
