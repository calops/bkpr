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
    /// Whether a pointer hits visible metric/detail content, excluding the rim and footer.
    pub fn content_contains(self, x: u16, y: u16) -> bool {
        x >= self.body.x
            && x < self.body.x.saturating_add(self.body.width)
            && y >= self.body.y
            && y < self.body.y.saturating_add(self.body.height)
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

struct Columns {
    icon: Rect,
    caption: Rect,
    state: Rect,
    value: Rect,
    track: Rect,
    trailing: Rect,
    gauge_caption: u16,
}

impl Columns {
    fn new<'a>(bounds: Rect, rows: impl Iterator<Item = Row<'a>>) -> Self {
        let (mut icon, mut caption, mut state, mut value) = (0, 0, 0, 0);
        let mut gauge_caption = 0;
        for row in rows {
            if let Row::Metric {
                icon: i,
                label: l,
                state: s,
                value: v,
                ..
            } = row
            {
                icon = icon.max(text_width(i));
                caption = caption.max(text_width(l));
                state = state.max(text_width(s));
                value = value.max(text_width(v));
            }
            if let Row::Gauge { label, .. } = row {
                gauge_caption = gauge_caption.max(text_width(label));
            }
        }
        let width = bounds.width;
        let icon = (icon.min(usize::from(width))) as u16;
        let trailing = (width / 4).clamp(3, 6).min(width.saturating_sub(icon + 1));
        let caption = caption.min(usize::from((width / 3).max(2))) as u16;
        let state = state.min(usize::from(
            width.saturating_sub(icon + trailing + caption + 3),
        )) as u16;
        let value = value.min(usize::from(
            width.saturating_sub(icon + caption + state + trailing + 3),
        )) as u16;
        let column = |x, width| Rect {
            x: bounds.x + x,
            y: 0,
            width,
            height: 1,
        };
        let caption_x = icon + u16::from(icon > 0);
        let state_x = caption_x + caption;
        let value_x = state_x + state + 1;
        let track_x = value_x + value + 1;
        let trailing_x = width - trailing;
        let track = trailing_x.saturating_sub(track_x + 1);
        Self {
            icon: column(0, icon),
            caption: column(caption_x, caption),
            state: column(state_x, state),
            value: column(value_x, value),
            track: column(track_x, if track >= 4 { track } else { 0 }),
            trailing: column(trailing_x, trailing),
            gauge_caption: gauge_caption.min(usize::from(width.saturating_sub(4))) as u16,
        }
    }
}

pub(crate) fn paint<'a, I>(cells: &mut Frame, theme: &Theme, layout: Layout, rows: I)
where
    I: IntoIterator<Item = Row<'a>>,
    I::IntoIter: Clone,
{
    let rows = rows.into_iter();
    let columns = Columns::new(layout.body, rows.clone());
    for (index, row) in rows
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
                let caption_width = columns.gauge_caption;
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
                let at = |column: Rect| Rect {
                    y: bounds.y,
                    ..column
                };
                label(cells, theme, at(columns.icon), icon, role, 0);
                clipped_label(cells, theme, at(columns.caption), caption, role);
                label(cells, theme, at(columns.state), state, state_role, 0);
                let value_width = text_width(value).min(usize::from(columns.value.width)) as u16;
                clipped_label(
                    cells,
                    theme,
                    Rect {
                        x: columns.value.x + columns.value.width - value_width,
                        width: value_width,
                        ..at(columns.value)
                    },
                    value,
                    role,
                );
                let time_width =
                    text_width(trailing).min(usize::from(columns.trailing.width)) as u16;
                clipped_label(
                    cells,
                    theme,
                    Rect {
                        x: columns.trailing.x + columns.trailing.width - time_width,
                        width: time_width,
                        ..at(columns.trailing)
                    },
                    trailing,
                    role,
                );
                if let Some(fraction) = fraction {
                    gauge(cells, theme, at(columns.track), fraction, role);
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
        if x >= filled {
            cells.rows[usize::from(bounds.y)].cells[usize::from(bounds.x + x)]
                .style
                .faint = true;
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
    fn mixed_amounts_and_times_share_track_ends_and_only_the_unfilled_track_is_faint() {
        let mut frame = crate::blank(bkpr_protocol::Size {
            cols: 40,
            rows: 4,
            cell_width: 10,
            cell_height: 20,
        });
        let popup = popup::Layout::new(Rect {
            x: 0,
            y: 0,
            width: 40,
            height: 4,
        })
        .unwrap();
        let rows = [
            Row::Metric {
                icon: "\u{ec82}",
                label: "5h",
                value: "0%",
                state: "",
                state_role: Role::Muted,
                fraction: Some(0.0),
                trailing: "<1m",
                role: Role::Success,
            },
            Row::Metric {
                icon: "\u{ec82}",
                label: "7d",
                value: "25%",
                state: "",
                state_role: Role::Muted,
                fraction: Some(0.25),
                trailing: "2d3h",
                role: Role::Success,
            },
        ];
        paint(
            &mut frame,
            &Theme::default(),
            Layout::new(popup, 2, Viewport::default()),
            rows,
        );
        let span = |y: usize| {
            let cells = &frame.rows[y].cells;
            (
                cells
                    .iter()
                    .position(|cell| matches!(cell.text.as_str(), "━" | "─"))
                    .unwrap(),
                cells
                    .iter()
                    .rposition(|cell| matches!(cell.text.as_str(), "━" | "─"))
                    .unwrap(),
            )
        };
        assert_eq!(span(1), span(2));
        for row in &frame.rows[1..3] {
            for cell in &row.cells {
                if cell.text == "─" {
                    assert!(cell.style.faint);
                }
                if cell.text == "━" {
                    assert!(!cell.style.faint);
                }
            }
        }
        let percent = |y: usize| {
            frame.rows[y]
                .cells
                .iter()
                .position(|cell| cell.text == "%")
                .unwrap()
        };
        assert_eq!(percent(1), percent(2));
    }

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
        assert!(layout.content_contains(3, 1));
        assert!(!layout.content_contains(0, 1));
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
