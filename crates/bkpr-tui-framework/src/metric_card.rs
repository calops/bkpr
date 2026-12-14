//! Scrollable, variable-height metric cards with caller-owned labels and semantic ink.
use crate::{Rect, Role, Theme, caption_prefix, popup, text, text_width};
use bkpr_protocol::{ColorSource, Frame};

/// An identifying glyph with caller-owned palette fallback and optional catalog color.
#[derive(Clone, Copy, Debug)]
pub struct Icon<'a> {
    /// Trusted identifying glyph.
    pub glyph: &'a str,
    /// Semantic fallback when truecolor or the actual face is unknown.
    pub role: Role,
    /// Optional catalog RGB or native palette ink, contrast-normalized against the actual face.
    pub color: Option<ColorSource>,
}

/// One sanitized display row; no provider, account or measurement policy lives here.
#[derive(Clone, Copy, Debug)]
pub enum Row<'a> {
    /// A left caption and a right-aligned value. Values take priority when space is narrow.
    Text {
        /// Apply shared hue-preserving deemphasis to this row, independently from its roles.
        deemphasized: bool,
        /// Optional leading identity, painted independently from ordinary text.
        icon: Option<Icon<'a>>,
        /// Trusted single-line caption.
        label: &'a str,
        /// Trusted single-line value.
        value: &'a str,
        /// Optional badge glyph and independent emphasis for the trailing value.
        badge: Option<Badge<'a>>,
        /// Caller-selected semantic ink.
        role: Role,
    },
    /// A bounded fractional gauge followed by an optional right-aligned caption.
    Gauge {
        /// Apply shared hue-preserving deemphasis to this row, independently from its roles.
        deemphasized: bool,
        /// Filled fraction; finite values are clamped to 0..=1, nonfinite values show no bar.
        fraction: f64,
        /// Trusted single-line caption, such as a reset time.
        label: &'a str,
        /// Caller-selected semantic ink for the filled portion.
        role: Role,
        /// Caller-selected caption ink, independent of the filled portion.
        label_role: Role,
    },
    /// One compact metric: identifying icon, caption/status, amount, optional gauge and trailing time.
    Metric {
        /// Apply shared hue-preserving deemphasis to every ink after ordinary row painting.
        deemphasized: bool,
        /// Leading identity, painted independently from the metric severity.
        icon: Icon<'a>,
        /// Short normalized caption.
        label: &'a str,
        /// Compact native amount or normalized used percentage.
        value: &'a str,
        /// Amount/percentage ink selected independently from surrounding text.
        value_role: Role,
        /// Filled track ink selected independently from its caption and amount.
        gauge_role: Role,
        /// Caller-supplied state badges, retained when the caption must clip.
        state: &'a str,
        /// Semantic ink for state badges, independent of amount severity.
        state_role: Role,
        /// Optional filled fraction; only the gauge is clamped.
        fraction: Option<f64>,
        /// Bare right-aligned relative time or unknown marker.
        trailing: &'a str,
        /// Relative-time ink; unknown/stale time may be muted without changing the amount.
        trailing_role: Role,
        /// Caption ink, independent of every other metric column.
        role: Role,
    },
}

/// An identifying glyph after a right-aligned value, inset from the rim when it fits.
#[derive(Clone, Copy, Debug)]
pub struct Badge<'a> {
    /// Trusted single-line glyph. Omitted before clipping the associated value.
    pub glyph: &'a str,
    /// Deemphasize the badge and its value independently of the caption.
    pub deemphasized: bool,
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
    value: Rect,
    track: Rect,
    trailing: Rect,
    gauge_caption: u16,
}

impl Columns {
    fn new<'a>(bounds: Rect, rows: impl Iterator<Item = Row<'a>>) -> Self {
        let (mut icon, mut caption, mut value) = (0, 0, 0);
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
                icon = icon.max(text_width(i.glyph));
                caption = caption.max(text_width(l) + text_width(s));
                value = value.max(text_width(v));
            }
            if let Row::Gauge { label, .. } = row {
                gauge_caption = gauge_caption.max(text_width(label));
            }
        }
        let width = bounds.width;
        let icon = (icon.min(usize::from(width))) as u16;
        let trailing = (width / 4).clamp(5, 6).min(width.saturating_sub(icon + 1));
        let caption = caption.min(usize::from((width / 3).max(2))) as u16;
        let has_value = value > 0;
        let value = value.min(usize::from(
            width.saturating_sub(icon + caption + trailing + 3),
        )) as u16;
        let column = |x: u16, width: u16| {
            let x = x.min(bounds.width);
            Rect {
                x: bounds.x + x,
                y: 0,
                width: width.min(bounds.width - x),
                height: 1,
            }
        };
        let caption_x = icon + u16::from(icon > 0);
        let value_x = caption_x + caption + 1;
        let track_x = value_x + value + 1;
        let trailing_x = width - trailing;
        let track = trailing_x.saturating_sub(track_x + 1);
        let mut columns = Self {
            icon: column(0, icon),
            caption: column(caption_x, caption),
            value: column(value_x, value),
            track: column(track_x, if track >= 4 { track } else { 0 }),
            trailing: column(trailing_x, trailing),
            gauge_caption: gauge_caption.min(usize::from(width.saturating_sub(4))) as u16,
        };
        if has_value && columns.value.width == 0 && width > 0 {
            columns.icon = column(0, icon.min(width - 1));
            columns.caption = column(width, 0);
            columns.value = column(width - 1, 1);
            columns.track = column(width, 0);
            columns.trailing = column(width, 0);
        }
        columns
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
        let deemphasized = match row {
            Row::Text { deemphasized, .. }
            | Row::Gauge { deemphasized, .. }
            | Row::Metric { deemphasized, .. } => deemphasized,
        };
        match row {
            Row::Text {
                icon,
                label: caption,
                value,
                badge,
                role,
                ..
            } => {
                let value_width = badge.map_or(0, |_| text_width(value));
                let glyph_width = badge
                    .map(|badge| text_width(badge.glyph))
                    .filter(|&width| {
                        width > 0 && value_width + width + 2 <= usize::from(bounds.width)
                    })
                    .unwrap_or(0) as u16;
                let suffix = if glyph_width > 0 { glyph_width + 2 } else { 0 };
                let right = bounds.width - suffix;
                let width = if badge.is_some() {
                    value_width.min(usize::from(right)) as u16
                } else {
                    caption_prefix(value, right).1
                };
                let value_bounds = Rect {
                    x: bounds.x + right - width,
                    width,
                    ..bounds
                };
                if let Some(badge) = badge {
                    clipped_label(cells, theme, value_bounds, value, role);
                    if glyph_width > 0 {
                        label(
                            cells,
                            theme,
                            Rect {
                                x: bounds.x + right + 1,
                                width: glyph_width,
                                ..bounds
                            },
                            badge.glyph,
                            role,
                            0,
                        );
                    }
                    if badge.deemphasized {
                        dim_ink(
                            cells,
                            theme,
                            Rect {
                                width: width + suffix,
                                ..value_bounds
                            },
                        );
                    }
                } else {
                    label(cells, theme, value_bounds, value, role, 0);
                }
                let caption_area = Rect {
                    width: (right - width).saturating_sub(u16::from(width + suffix > 0)),
                    ..bounds
                };
                let mut caption_bounds = caption_area;
                if let Some(icon) = icon {
                    let icon_width =
                        text_width(icon.glyph).min(usize::from(caption_bounds.width)) as u16;
                    paint_icon(
                        cells,
                        theme,
                        Rect {
                            width: icon_width,
                            ..caption_bounds
                        },
                        icon,
                    );
                    let used = icon_width.saturating_add(1).min(caption_bounds.width);
                    caption_bounds.x += used;
                    caption_bounds.width -= used;
                }
                label(cells, theme, caption_bounds, caption, role, 0);
                if deemphasized {
                    dim_ink(
                        cells,
                        theme,
                        if badge.is_some() {
                            caption_area
                        } else {
                            bounds
                        },
                    );
                }
                continue;
            }
            Row::Gauge {
                fraction,
                label: caption,
                role,
                label_role,
                ..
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
                    label_role,
                    0,
                );
            }
            Row::Metric {
                icon,
                label: caption,
                value,
                value_role,
                gauge_role,
                state,
                state_role,
                fraction,
                trailing,
                trailing_role,
                role,
                ..
            } => {
                let at = |column: Rect| Rect {
                    y: bounds.y,
                    ..column
                };
                paint_icon(cells, theme, at(columns.icon), icon);
                let value_width = text_width(value).min(usize::from(columns.value.width)) as u16;
                let state_width = text_width(state).min(usize::from(columns.caption.width)) as u16;
                let caption_width = columns.caption.width.max(
                    (text_width(caption) + usize::from(state_width)).min(usize::from(
                        columns.caption.width + columns.value.width - value_width,
                    )) as u16,
                );
                clipped_label(
                    cells,
                    theme,
                    Rect {
                        width: caption_width - state_width,
                        ..at(columns.caption)
                    },
                    caption,
                    role,
                );
                label(
                    cells,
                    theme,
                    Rect {
                        x: columns.caption.x + caption_width - state_width,
                        width: state_width,
                        ..at(columns.caption)
                    },
                    state,
                    state_role,
                    0,
                );
                clipped_label(
                    cells,
                    theme,
                    Rect {
                        x: columns.value.x + columns.value.width - value_width,
                        width: value_width,
                        ..at(columns.value)
                    },
                    value,
                    value_role,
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
                    trailing_role,
                );
                if let Some(fraction) = fraction {
                    gauge(cells, theme, at(columns.track), fraction, gauge_role);
                }
            }
        }
        if deemphasized {
            dim_ink(cells, theme, bounds);
        }
    }
}

fn dim_ink(cells: &mut Frame, theme: &Theme, bounds: Rect) {
    if let Some(row) = cells.rows.get_mut(usize::from(bounds.y)) {
        for cell in row
            .cells
            .iter_mut()
            .skip(usize::from(bounds.x))
            .take(usize::from(bounds.width))
        {
            if cell.text != " " || cell.style.inverse || cell.style.underline != 0 {
                theme.deemphasize(&mut cell.style);
            }
        }
    }
}

fn paint_icon(cells: &mut Frame, theme: &Theme, bounds: Rect, icon: Icon<'_>) {
    label(cells, theme, bounds, icon.glyph, icon.role, 0);
    if let Some(source) = icon.color
        && let Some(row) = cells.rows.get_mut(usize::from(bounds.y))
        && let Some(span) = row
            .cells
            .get_mut(usize::from(bounds.x)..usize::from(bounds.x + bounds.width))
        && let Some(foreground) = span.first().and_then(|cell| {
            theme
                .icon_ink(source, cell.style.background_source)
                .map(ColorSource::Rgb)
                .or_else(|| matches!(source, ColorSource::Palette(_)).then_some(source))
        })
    {
        for cell in span {
            cell.style.foreground = theme.resolve_foreground(foreground);
            cell.style.foreground_source = foreground;
            cell.style.faint = false;
            cell.style.inverse = false;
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
    #[test]
    fn text_badge_keeps_its_inset_and_independent_emphasis_or_yields_to_the_count() {
        for (columns, count, expected) in [(24, "12", "12 X "), (4, "12", "12"), (4, "123", "1…")]
        {
            let size = bkpr_protocol::Size {
                cols: columns,
                rows: popup::Layout::height(1),
                cell_width: 10,
                cell_height: 20,
            };
            let popup = popup::Layout::new(Rect {
                x: 0,
                y: 0,
                width: size.cols,
                height: size.rows,
            })
            .unwrap();
            let layout = Layout::new(popup, 1, Viewport::default());
            let mut frame = crate::blank(size);
            paint(
                &mut frame,
                &Theme::default(),
                layout,
                [Row::Text {
                    deemphasized: false,
                    icon: None,
                    label: "Provider",
                    value: count,
                    badge: Some(Badge {
                        glyph: "X",
                        deemphasized: true,
                    }),
                    role: Role::Base,
                }],
            );
            let body = popup.body();
            let cells = &frame.rows[usize::from(body.y)].cells
                [usize::from(body.x)..usize::from(body.x + body.width)];
            let contents: String = cells.iter().map(|cell| cell.text.as_str()).collect();
            if columns == 24 {
                assert!(contents.starts_with("Provider"));
                assert!(!cells[0].style.faint);
                assert!(cells[cells.len() - 2].style.faint);
            }
            assert!(contents.ends_with(expected), "{contents:?}");
        }
    }

    #[test]
    fn palette_icon_hints_keep_native_fallback_and_resolve_only_the_identifying_glyph() {
        let size = bkpr_protocol::Size {
            cols: 24,
            rows: popup::Layout::height(2),
            cell_width: 10,
            cell_height: 20,
        };
        let mut frame = crate::blank(size);
        let popup = popup::Layout::new(Rect {
            x: 0,
            y: 0,
            width: size.cols,
            height: size.rows,
        })
        .unwrap();
        let layout = Layout::new(popup, 2, Viewport::default());
        let rows = [4, 5].map(|index| Row::Text {
            deemphasized: false,
            icon: Some(Icon {
                glyph: "X",
                role: Role::Info,
                color: Some(ColorSource::Palette(index)),
            }),
            label: "caption",
            value: "84%",
            badge: None,
            role: Role::Base,
        });
        let mut theme = Theme::default();
        paint(&mut frame, &theme, layout, rows);
        let x = usize::from(popup.body().x);
        let y = usize::from(popup.body().y);
        for (offset, index) in [4, 5].into_iter().enumerate() {
            assert_eq!(
                frame.rows[y + offset].cells[x].style.foreground_source,
                ColorSource::Palette(index)
            );
            assert_eq!(
                frame.rows[y + offset].cells[x + 2].style.foreground_source,
                theme.style(Role::Base).foreground_source
            );
        }
        let text: Vec<_> = frame
            .rows
            .iter()
            .map(|row| {
                row.cells
                    .iter()
                    .map(|cell| cell.text.clone())
                    .collect::<Vec<_>>()
            })
            .collect();
        let mut colors = crate::ColorProbe {
            truecolor: true,
            background: Some([0; 3]),
            foreground: Some([240; 3]),
            ..Default::default()
        };
        colors.palette.insert(4, [60, 130, 220]);
        colors.palette.insert(5, [220, 70, 200]);
        theme.update(&colors, 0, |_| {
            let base = std::array::from_fn(|_| crate::default_style());
            crate::theme::ThemeStyles {
                selected: base.clone(),
                panel: base.clone(),
                base,
            }
        });
        paint(&mut frame, &theme, layout, rows);
        let first = &frame.rows[y].cells[x].style;
        let second = &frame.rows[y + 1].cells[x].style;
        assert!(matches!(first.foreground_source, ColorSource::Rgb(_)));
        assert!(first.foreground[2] > first.foreground[0]);
        assert!(second.foreground[0] > second.foreground[1]);
        assert_ne!(first.foreground, second.foreground);
        assert_eq!(
            text,
            frame
                .rows
                .iter()
                .map(|row| row
                    .cells
                    .iter()
                    .map(|cell| cell.text.clone())
                    .collect::<Vec<_>>())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn whole_row_deemphasis_composes_all_inks_and_restores_without_geometry_changes() {
        let mut theme = Theme::default();
        let probe = crate::ColorProbe {
            truecolor: true,
            background: Some([1, 2, 3]),
            ..Default::default()
        };
        theme.update(&probe, 0, |_| {
            let base = std::array::from_fn(|index| {
                let mut style = crate::default_style();
                style.foreground = [40 + index as u8 * 10, 160, 220];
                style.foreground_source = ColorSource::Rgb(style.foreground);
                style
            });
            crate::theme::ThemeStyles {
                selected: base.clone(),
                panel: base.clone(),
                base,
            }
        });
        let size = bkpr_protocol::Size {
            cols: 50,
            rows: popup::Layout::height(2),
            cell_width: 10,
            cell_height: 20,
        };
        let mut frame = crate::blank(size);
        for cell in frame.rows.iter_mut().flat_map(|row| &mut row.cells) {
            cell.style.background = [20, 40, 60];
            cell.style.background_source = ColorSource::Rgb(cell.style.background);
        }
        let popup = popup::Layout::new(Rect {
            x: 0,
            y: 0,
            width: size.cols,
            height: size.rows,
        })
        .unwrap();
        let layout = Layout::new(popup, 2, Viewport::default());
        let full = Row::Metric {
            deemphasized: false,
            icon: Icon {
                glyph: "X",
                role: Role::Info,
                color: Some(ColorSource::Rgb([230, 130, 80])),
            },
            label: "caption",
            value: "84%",
            state: "!",
            state_role: Role::Base,
            fraction: Some(0.75),
            trailing: "1h59m",
            trailing_role: Role::Base,
            role: Role::Base,
            value_role: Role::Error,
            gauge_role: Role::Error,
        };
        let mut dim = full;
        if let Row::Metric { deemphasized, .. } = &mut dim {
            *deemphasized = true;
        }
        paint(&mut frame, &theme, layout, [full, dim]);
        let y = usize::from(popup.body().y);
        for (full, dim) in frame.rows[y].cells.iter().zip(&frame.rows[y + 1].cells) {
            assert_eq!(full.text, dim.text);
            assert_eq!(full.width, dim.width);
            assert_eq!(full.style.background_source, dim.style.background_source);
            assert_eq!(full.style.faint, dim.style.faint);
            if full.text != " " {
                for channel in 0..3 {
                    let expected = ((u16::from(full.style.foreground[channel])
                        + u16::from(full.style.background[channel]))
                        / 2) as u8;
                    assert!(
                        dim.style.foreground[channel].abs_diff(expected) <= 1,
                        "{}",
                        full.text
                    );
                }
            }
        }
        paint(&mut frame, &theme, layout, [full, full]);
        assert_eq!(frame.rows[y].cells, frame.rows[y + 1].cells);
    }

    use super::*;
    #[test]
    fn compact_metrics_never_overwrite_the_rim_at_admitted_narrow_widths() {
        for width in 4..=22 {
            for glyph in ["X", "界"] {
                let size = bkpr_protocol::Size {
                    cols: width,
                    rows: 3,
                    cell_width: 10,
                    cell_height: 20,
                };
                let popup = popup::Layout::new(Rect {
                    x: 0,
                    y: 0,
                    width,
                    height: 3,
                })
                .unwrap();
                let body = popup.body();
                let mut frame = crate::blank(size);
                for row in &mut frame.rows {
                    for cell in &mut row.cells {
                        cell.text = "│".into();
                    }
                }
                paint(
                    &mut frame,
                    &Theme::default(),
                    Layout::new(popup, 1, Viewport::default()),
                    [Row::Metric {
                        deemphasized: false,
                        icon: Icon {
                            glyph,
                            role: Role::Info,
                            color: None,
                        },
                        label: "5h",
                        value: "25%",
                        value_role: Role::Base,
                        gauge_role: Role::Success,
                        state: "",
                        state_role: Role::Base,
                        fraction: None,
                        trailing: "?",
                        trailing_role: Role::Base,
                        role: Role::Base,
                    }],
                );
                for (y, row) in frame.rows.iter().enumerate() {
                    for (x, cell) in row.cells.iter().enumerate() {
                        if x < usize::from(body.x)
                            || x >= usize::from(body.x + body.width)
                            || y != usize::from(body.y)
                        {
                            assert_eq!(
                                cell.text, "│",
                                "metric escaped {width}-column body at {x},{y}"
                            );
                        }
                    }
                }
                if width == 4 {
                    assert_eq!(frame.rows[1].cells[2].text, "…");
                }
            }
        }
    }

    #[test]
    fn eighteen_body_cells_keep_resets_count_and_complete_numeric_countdowns() {
        let width = 18 + 22 - popup::Layout::body_width(22);
        let height = popup::Layout::height(2);
        let mut frame = crate::blank(bkpr_protocol::Size {
            cols: width,
            rows: height,
            cell_width: 10,
            cell_height: 20,
        });
        let popup = popup::Layout::new(Rect {
            x: 0,
            y: 0,
            width,
            height,
        })
        .unwrap();
        assert_eq!(popup.body().width, 18);
        let layout = Layout::new(popup, 2, Viewport::default());
        let rows = [
            Row::Metric {
                deemphasized: false,
                icon: Icon {
                    glyph: "\u{ec81}",
                    role: Role::Success,
                    color: None,
                },
                label: "Resets",
                value: "3",
                state: "~",
                state_role: Role::Muted,
                fraction: None,
                trailing: "1h59m",
                role: Role::Base,
                value_role: Role::Base,
                gauge_role: Role::Muted,
                trailing_role: Role::Base,
            },
            Row::Metric {
                deemphasized: false,
                icon: Icon {
                    glyph: "\u{ec82}",
                    role: Role::Warning,
                    color: None,
                },
                label: "5h",
                value: "25%",
                state: "!",
                state_role: Role::Warning,
                fraction: Some(0.25),
                trailing: "1h59m",
                role: Role::Base,
                value_role: Role::Success,
                gauge_role: Role::Success,
                trailing_role: Role::Base,
            },
        ];
        paint(&mut frame, &Theme::default(), layout, rows);
        let line = |y: usize| {
            frame.rows[y]
                .cells
                .iter()
                .map(|cell| cell.text.as_str())
                .collect::<String>()
        };
        let y = usize::from(popup.body().y);
        assert!(line(y).contains("Resets"));
        assert!(line(y).contains('3'));
        assert!(line(y).trim_end().ends_with("1h59m"));
        assert!(line(y + 1).contains("25%"));
        assert!(line(y + 1).contains('!'));
        assert!(line(y + 1).trim_end().ends_with("1h59m"));
    }

    #[test]
    fn mixed_amounts_and_times_share_track_ends_and_only_the_unfilled_track_is_faint() {
        let mut theme = Theme::default();
        theme.update(&crate::ColorProbe::default(), 0, |_| {
            let mut base = std::array::from_fn(|_| crate::default_style());
            for (role, foreground) in [
                (Role::Base, [240, 240, 240]),
                (Role::Muted, [100, 100, 100]),
                (Role::Success, [0, 220, 0]),
                (Role::Warning, [240, 180, 0]),
                (Role::Error, [240, 0, 0]),
            ] {
                base[role as usize].foreground = foreground;
                base[role as usize].foreground_source = ColorSource::Rgb(foreground);
            }
            crate::theme::ThemeStyles {
                selected: base.clone(),
                panel: base.clone(),
                base,
            }
        });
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
                deemphasized: false,
                icon: Icon {
                    glyph: "\u{ec82}",
                    role: Role::Warning,
                    color: None,
                },
                label: "5h",
                value: "0%",
                state: "",
                state_role: Role::Muted,
                fraction: Some(0.0),
                trailing: "<1m",
                role: Role::Base,
                value_role: Role::Error,
                gauge_role: Role::Success,
                trailing_role: Role::Base,
            },
            Row::Metric {
                deemphasized: false,
                icon: Icon {
                    glyph: "\u{ec82}",
                    role: Role::Warning,
                    color: None,
                },
                label: "7d",
                value: "25%",
                state: "",
                state_role: Role::Muted,
                fraction: Some(0.25),
                trailing: "2d3h",
                role: Role::Base,
                value_role: Role::Error,
                gauge_role: Role::Success,
                trailing_role: Role::Base,
            },
        ];
        paint(
            &mut frame,
            &theme,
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
        for (glyph, role) in [
            ("\u{ec82}", Role::Warning),
            ("%", Role::Error),
            ("h", Role::Base),
            ("m", Role::Base),
        ] {
            let cell = frame.rows[1]
                .cells
                .iter()
                .find(|cell| cell.text == glyph)
                .unwrap();
            assert_eq!(
                cell.style.foreground,
                theme.style(role).foreground,
                "{glyph}"
            );
        }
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
                deemphasized: false,
                icon: Icon {
                    glyph: "\u{ec82}",
                    role: Role::Info,
                    color: None,
                },
                label: "7d",
                value: "65%",
                state: "\u{f045a}\u{f033e}",
                fraction: Some(0.65),
                trailing: "2d3h",
                role: Role::Warning,
                value_role: Role::Warning,
                gauge_role: Role::Warning,
                trailing_role: Role::Base,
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
                    deemphasized: false,
                    icon: None,
                    label: "👩‍💻 model",
                    value: "25% left",
                    badge: None,
                    role: Role::Base,
                },
                Row::Gauge {
                    deemphasized: false,
                    fraction: f64::NAN,
                    label: "Unknown",
                    role: Role::Muted,
                    label_role: Role::Muted,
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
