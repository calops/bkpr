//! Scrollable, variable-height metric cards with caller-owned labels and semantic ink.
use crate::{Rect, Role, Theme, caption_prefix, popup, text, text_width};
use bkpr_protocol::Frame;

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
    /// One compact metric: identifying icon, caption/status, amount, optional gauge and trailing time.
    Metric {
        /// Trusted identifying glyph at the left edge.
        icon: &'a str,
        /// Short normalized caption.
        label: &'a str,
        /// Compact native amount or normalized used percentage.
        value: &'a str,
        /// Caller-supplied state badges, retained when the caption must clip.
        state: &'a str,
        /// Semantic ink for state badges, independent of amount severity.
        state_role: Role,
        /// Optional filled fraction; only the gauge is clamped.
        fraction: Option<f64>,
        /// Bare right-aligned relative time or unknown marker.
        trailing: &'a str,
        /// Caller-selected semantic ink.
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
    details: bool,
}

impl Viewport {
    /// Switch compact/full content and return to its first row.
    pub fn toggle_details(&mut self) {
        self.details = !self.details;
        self.offset = 0;
    }

    /// Whether the full content is selected.
    pub fn details(self) -> bool {
        self.details
    }

    /// Borrow the active content without caller-owned presentation branches.
    pub fn select<'a, T>(self, summary: &'a [T], details: &'a [T]) -> &'a [T] {
        if self.details { details } else { summary }
    }

    /// Mutably borrow the same content used for layout and painting.
    pub fn select_mut<'a, T>(self, summary: &'a mut [T], details: &'a mut [T]) -> &'a mut [T] {
        if self.details { details } else { summary }
    }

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
    popup: popup::Layout,
    body: Rect,
    offset: usize,
    total: usize,
}

impl Layout {
    /// Apply a retained viewport to the shared popup's content area.
    pub fn new(popup: popup::Layout, total: usize, viewport: Viewport) -> Self {
        let body = popup.body();
        Self {
            popup,
            body,
            offset: viewport
                .offset
                .min(total.saturating_sub(usize::from(body.height))),
            total,
        }
    }

    /// Shared chrome, content and pointer footprint.
    pub fn popup(self) -> popup::Layout {
        self.popup
    }

    /// Translate the footprint into its retained local surface.
    pub fn local(self) -> Self {
        let popup = self.popup.local();
        Self {
            popup,
            body: popup.body(),
            ..self
        }
    }

    /// Complete face and pointer footprint, identical in both presentation modes.
    pub fn outer(self) -> Rect {
        self.popup.outer()
    }

    /// Display-row range currently visible within the content viewport.
    pub fn visible(self) -> std::ops::Range<usize> {
        self.offset..(self.offset + usize::from(self.body.height)).min(self.total)
    }
    /// Whether a pointer hits the shared disclosure title, never its body or resize rim.
    pub fn title_contains(self, x: u16, y: u16) -> bool {
        let title = self.popup.interior();
        y == title.y && x >= title.x && x < title.x.saturating_add(title.width)
    }

    /// Hint indicating additional rows before or after this viewport.
    pub fn indicator(self) -> &'static str {
        match (self.offset > 0, self.visible().end < self.total) {
            (true, true) => "↕",
            (true, false) => "↑",
            (false, true) => "↓",
            _ => "",
        }
    }
}

pub(crate) fn paint<'a>(
    cells: &mut Frame,
    theme: &Theme,
    layout: Layout,
    rows: impl IntoIterator<Item = Row<'a>>,
) {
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
                gauge(
                    cells,
                    theme,
                    Rect {
                        width: gauge_width,
                        ..bounds
                    },
                    fraction,
                    role,
                );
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
            Row::Metric {
                icon,
                label: caption,
                value,
                state,
                state_role,
                fraction,
                trailing,
                role,
            } => {
                let trailing_width = text_width(trailing).min(usize::from(
                    (bounds.width / 3)
                        .max(3)
                        .min(bounds.width.saturating_sub(4)),
                )) as u16;
                let trailing_x = bounds.x + bounds.width - trailing_width;
                clipped_label(
                    cells,
                    theme,
                    Rect {
                        x: trailing_x,
                        width: trailing_width,
                        ..bounds
                    },
                    trailing,
                    role,
                );
                let left_width = bounds
                    .width
                    .saturating_sub(trailing_width + u16::from(trailing_width > 0));
                let (_, icon_width) = caption_prefix(icon, left_width);
                label(
                    cells,
                    theme,
                    Rect {
                        width: icon_width,
                        ..bounds
                    },
                    icon,
                    role,
                    0,
                );
                let mut x = bounds.x + icon_width + u16::from(icon_width > 0);
                let available = (bounds.x + left_width).saturating_sub(x);
                let (_, state_width) = caption_prefix(state, available);
                let value_budget =
                    available.saturating_sub(state_width + text_width(caption).min(2) as u16 + 1);
                let (_, value_width) = caption_prefix(value, value_budget);
                let caption_width = available
                    .saturating_sub(state_width + value_width + u16::from(value_width > 0));
                let (_, caption_width) = caption_prefix(caption, caption_width);
                label(
                    cells,
                    theme,
                    Rect {
                        x,
                        width: caption_width,
                        ..bounds
                    },
                    caption,
                    role,
                    0,
                );
                x += caption_width;
                label(
                    cells,
                    theme,
                    Rect {
                        x,
                        width: state_width,
                        ..bounds
                    },
                    state,
                    state_role,
                    0,
                );
                x += state_width + u16::from(value_width > 0);
                clipped_label(
                    cells,
                    theme,
                    Rect {
                        x,
                        width: value_width,
                        ..bounds
                    },
                    value,
                    role,
                );
                x += value_width;
                let spare = (bounds.x + left_width).saturating_sub(x);
                if spare >= 5
                    && let Some(fraction) = fraction
                {
                    gauge(
                        cells,
                        theme,
                        Rect {
                            x: x + 1,
                            width: spare - 1,
                            ..bounds
                        },
                        fraction,
                        role,
                    );
                }
            }
        }
    }
}

fn clipped_label(cells: &mut Frame, theme: &Theme, bounds: Rect, value: &str, role: Role) {
    if text_width(value) <= usize::from(bounds.width) {
        label(cells, theme, bounds, value, role, 0);
    } else if bounds.width > 0 {
        label(cells, theme, bounds, value, role, 1);
        label(
            cells,
            theme,
            Rect {
                x: bounds.x + bounds.width - 1,
                width: 1,
                ..bounds
            },
            "…",
            role,
            0,
        );
    }
}

fn gauge(cells: &mut Frame, theme: &Theme, bounds: Rect, fraction: f64, role: Role) {
    if !fraction.is_finite() {
        return;
    }
    let filled = (fraction.clamp(0.0, 1.0) * f64::from(bounds.width)).round() as u16;
    for x in 0..bounds.width {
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
    fn compact_metrics_keep_identity_amount_states_and_bare_time_on_a_narrow_row() {
        let mut frame = crate::blank(bkpr_protocol::Size {
            cols: 22,
            rows: 4,
            cell_width: 10,
            cell_height: 20,
        });
        let popup = popup::Layout::new(Rect {
            x: 0,
            y: 0,
            width: 22,
            height: 4,
        })
        .unwrap();
        let layout = Layout::new(popup, 1, Viewport::default());
        paint(
            &mut frame,
            &Theme::default(),
            layout,
            [Row::Metric {
                icon: "\u{ec82}",
                label: "7d",
                value: "65%",
                state: "\u{f045a}\u{f033e}",
                fraction: Some(0.65),
                trailing: "2d3h",
                role: Role::Warning,
                state_role: Role::Muted,
            }],
        );
        let row: String = frame.rows[1]
            .cells
            .iter()
            .map(|cell| cell.text.as_str())
            .collect();
        for value in ["\u{ec82}", "7d", "65%", "\u{f045a}", "\u{f033e}", "2d3h"] {
            assert!(row.contains(value), "{row:?} lost {value:?}");
        }
        assert!(row.trim_end().ends_with("2d3h"));
        assert!(layout.title_contains(3, 0));
        assert!(!layout.title_contains(3, 1));
    }

    #[test]
    fn scrolling_reaches_every_row_and_clamps_after_content_shrinks() {
        let area = Rect {
            x: 0,
            y: 2,
            width: 24,
            height: 20,
        };
        let mut viewport = Viewport::default();
        let fit = |total, viewport| {
            Layout::new(
                popup::Layout::bottom(area, area.width, 8, total).unwrap(),
                total,
                viewport,
            )
        };
        let layout = fit(40, viewport);
        assert_eq!(layout.visible(), 0..6);
        viewport.scroll(Scroll::Last, layout);
        let layout = fit(40, viewport);
        assert_eq!(layout.visible(), 34..40);
        viewport.scroll(Scroll::Pages(-1), layout);
        assert_eq!(fit(40, viewport).visible(), 28..34);
        assert_eq!(fit(2, viewport).visible(), 0..2);
    }

    #[test]
    fn narrow_cards_keep_values_and_whole_graphemes_inside_the_viewport() {
        let size = bkpr_protocol::Size {
            cols: 12,
            rows: 5,
            cell_width: 10,
            cell_height: 20,
        };
        let mut frame = crate::blank(size);
        let layout = Layout::new(
            popup::Layout::new(Rect {
                x: 0,
                y: 0,
                width: 12,
                height: 5,
            })
            .unwrap(),
            2,
            Viewport::default(),
        );
        let theme = Theme::default();
        paint(
            &mut frame,
            &theme,
            layout,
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
        );
        let row: String = frame.rows[1]
            .cells
            .iter()
            .map(|cell| cell.text.as_str())
            .collect();
        assert!(row.contains("25% left"));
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
