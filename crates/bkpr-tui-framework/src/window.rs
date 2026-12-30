//! Terminal-default, cell-based decorations for existing local scene frames.
//! No terminal output or graphics capabilities are assumed here.
use crate::{Rect, Role, RoleSpan, text};
use bkpr_protocol::{ColorSource, Frame, Size, Style};
use palette::{FromColor, Oklab, Srgb};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

/// Local text rectangle, content, and selection flag for surface painting.
pub type TextLine = (Rect, String, bool);

/// Single-cell corner style for a window frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Border {
    #[default]
    /// Square box-drawing corners.
    Plain,
    /// Rounded box-drawing corners.
    Rounded,
}

/// Semantic pane frame emphasis shared by plain and graphics-backed chrome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneChrome {
    /// Ordinary pane.
    Normal,
    /// Passive pointer-hovered pane: corner cue only.
    Hovered,
    /// Focused pane: owns the strongest outline, including shared cells.
    Focused,
}

impl Border {
    pub(crate) fn corners(self) -> (char, char, char, char) {
        match self {
            Self::Plain => ('┌', '┐', '└', '┘'),
            Self::Rounded => ('╭', '╮', '╰', '╯'),
        }
    }
}

/// Plain popup framing. Both treatments reserve the same rim cells for padding and titles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PopupRim {
    /// Delimit the popup with a rounded Unicode outline.
    #[default]
    Outline,
    /// Let the popup's background delimit the surface.
    Fill,
}

impl PopupRim {
    /// Use the fill only when both colors are known and perceptibly different.
    pub fn between(fill: ColorSource, backdrop: ColorSource) -> Self {
        let (ColorSource::Rgb(fill), ColorSource::Rgb(backdrop)) = (fill, backdrop) else {
            return Self::Outline;
        };
        if fill == backdrop {
            return Self::Outline;
        }
        let lab = |rgb| Oklab::from_color(Srgb::from(rgb).into_format::<f32>());
        let (a, b) = (lab(fill), lab(backdrop));
        if (a.l - b.l).powi(2) + (a.a - b.a).powi(2) + (a.b - b.b).powi(2) >= 0.04_f32.powi(2) {
            Self::Fill
        } else {
            Self::Outline
        }
    }

    /// Paint only the rim and its optional title, without moving the content area.
    pub fn rows(self, size: Size, title: &str) -> Vec<TextLine> {
        let mut rows = Vec::new();
        if size.cols >= 3 && size.rows >= 3 {
            if self == Self::Outline {
                return border_rows(size, title, Border::Rounded);
            }
            append_title(&mut rows, size, title);
        }
        rows
    }
}

/// Strip terminal controls, host image placeholders and directional formatting from metadata.
pub fn clean(value: &str) -> String {
    value.chars().filter(|c| printable(*c)).collect()
}
fn printable(c: char) -> bool {
    !c.is_control()
        && !matches!(c, '\u{10eeee}' | '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Fit sanitized text into `width` cells without splitting extended graphemes.
/// Leading zero-width graphemes are omitted; trailing marks remain with their base.
pub fn fit(value: &str, width: u16) -> String {
    let mut result = String::new();
    push_fit(&mut result, value, width);
    result
}

/// Single-line caption clipped to whole graphemes with a trailing ellipsis.
#[derive(Default)]
pub struct FittedCaption<'a> {
    text: std::borrow::Cow<'a, str>,
    /// Display width including the ellipsis.
    pub width: u16,
    /// Whether the caption ends with an ellipsis instead of the full text.
    pub ellipsis: bool,
}

impl<'a> FittedCaption<'a> {
    /// Sanitize metadata and fit it without splitting wide or combining graphemes.
    pub fn fit(text: &'a str, width: u16) -> Self {
        if width == 0 {
            return Self::default();
        }
        let text = if text.chars().all(printable) {
            std::borrow::Cow::Borrowed(text)
        } else {
            std::borrow::Cow::Owned(clean(text))
        };
        let mut start = 0;
        let mut columns = 0;
        let mut ellipsis_end = 0;
        let mut ellipsis_columns = 0;
        let mut end = text.len();
        let mut ellipsis = false;
        for (offset, glyph) in text.grapheme_indices(true) {
            let advance = unicode_width::UnicodeWidthStr::width(glyph);
            let next = offset + glyph.len();
            if columns == 0 && advance == 0 {
                start = next;
                ellipsis_end = next;
                continue;
            }
            if columns + advance > usize::from(width) {
                end = ellipsis_end;
                columns = ellipsis_columns + 1;
                ellipsis = true;
                break;
            }
            columns += advance;
            if columns < usize::from(width) {
                ellipsis_end = next;
                ellipsis_columns = columns;
            }
        }
        let text = match text {
            std::borrow::Cow::Borrowed(text) => std::borrow::Cow::Borrowed(&text[start..end]),
            std::borrow::Cow::Owned(mut text) => {
                text.truncate(end);
                text.replace_range(..start, "");
                std::borrow::Cow::Owned(text)
            }
        };
        Self {
            text,
            width: columns as u16,
            ellipsis,
        }
    }

    /// Append the fitted text and its ellipsis, if any, to a display label.
    pub fn push_to(&self, label: &mut String) {
        label.push_str(&self.text);
        if self.ellipsis {
            label.push('…');
        }
    }
}

/// Fit sanitized text by preserving the trailing whole graphemes and prefixing
/// an ellipsis when the full value exceeds `width` cells.
pub fn fit_end(value: &str, width: u16) -> String {
    if width == 0 {
        return String::new();
    }
    let value = if value.chars().all(printable) {
        std::borrow::Cow::Borrowed(value)
    } else {
        std::borrow::Cow::Owned(clean(value))
    };
    if crate::text_width(value.as_ref()) <= usize::from(width) {
        return value.into_owned();
    }
    let budget = usize::from(width).saturating_sub(1);
    let mut used = 0;
    let mut start = value.len();
    for (index, grapheme) in value.grapheme_indices(true).rev() {
        let cells = unicode_width::UnicodeWidthStr::width(grapheme);
        if used + cells > budget {
            break;
        }
        used += cells;
        start = index;
    }
    let mut fitted = String::with_capacity(value.len() - start + '…'.len_utf8());
    fitted.push('…');
    fitted.push_str(&value[start..]);
    fitted
}

/// Append at most `width` cells without joining leading marks to the preceding text.
pub(crate) fn push_fit(result: &mut String, value: &str, width: u16) -> usize {
    let value = if value.chars().all(printable) {
        std::borrow::Cow::Borrowed(value)
    } else {
        std::borrow::Cow::Owned(clean(value))
    };
    let mut columns = 0;
    let start = result.len();
    for grapheme in value.graphemes(true) {
        let advance = unicode_width::UnicodeWidthStr::width(grapheme);
        if columns + advance > usize::from(width) {
            break;
        }
        if advance != 0 || result.len() > start {
            result.push_str(grapheme);
        }
        columns += advance;
    }
    columns
}

/// Wrap a line of printable UI text by terminal cells, without splitting graphemes.
/// Prefer whitespace breaks; omit graphemes too wide for the entire row.
pub fn wrap_cells(value: &str, width: u16) -> impl Iterator<Item = String> + '_ {
    use unicode_width::UnicodeWidthStr as _;

    let value = if value.chars().all(printable) {
        std::borrow::Cow::Borrowed(value)
    } else {
        std::borrow::Cow::Owned(clean(value))
    };
    let mut offset = 0;
    std::iter::from_fn(move || {
        while width != 0 && offset < value.len() {
            let rest = value[offset..].trim_start();
            offset = value.len() - rest.len();
            let mut row = String::new();
            let mut used = 0;
            let mut boundary = None;
            let mut end = rest.len();
            for (index, glyph) in rest.grapheme_indices(true) {
                let cells = glyph.width();
                if cells > usize::from(width) || cells == 0 && row.is_empty() {
                    continue;
                }
                if glyph.chars().all(char::is_whitespace) && !row.ends_with(' ') {
                    boundary = Some((row.len(), index));
                }
                if used + cells > usize::from(width) {
                    end = index;
                    if let Some((keep, next)) = boundary.filter(|(keep, _)| *keep != 0) {
                        row.truncate(keep);
                        end = next;
                    }
                    break;
                }
                row.push_str(glyph);
                used += cells;
            }
            offset += end;
            if !row.is_empty() {
                return Some(row);
            }
        }
        None
    })
}

/// Center a wrapped heading and body in the given area, prioritizing heading rows.
/// Returns outer bounds, local paint rows and the local heading highlight region.
/// Tiny areas fall back to unframed text.
pub fn notice_rows<'a>(
    area: Rect,
    size: Size,
    title: &str,
    body: impl Iterator<Item = &'a str>,
    framed: bool,
) -> Option<(Rect, Vec<TextLine>, Rect)> {
    if area.width == 0 || area.height == 0 {
        return None;
    }
    let inset = u16::from(framed && area.width >= 3 && area.height >= 3);
    let width = area.width.saturating_sub(2 * inset).min(72);
    let capacity = usize::from(area.height - 2 * inset);
    let mut labels: Vec<_> = wrap_cells(title, width).take(capacity).collect();
    if labels.is_empty() {
        labels.push(String::new());
    }
    let heading_rows = labels.len();
    labels.extend(
        body.flat_map(str::lines)
            .flat_map(|line| wrap_cells(line, width))
            .take(capacity - heading_rows),
    );
    let columns = |label: &str| crate::text_width(label) as u16;
    let text_width = labels.iter().map(|label| columns(label)).max()?.max(1);
    let min_width = text_width + 2 * inset;
    let width = min_width + 2 * u16::from(inset != 0 && area.width - min_width >= 2);
    let height = labels.len() as u16 + 2 * inset;
    let outer = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    let mut rows = if inset != 0 {
        border_rows(outer.size(size), "", Border::Rounded)
    } else {
        Vec::new()
    };
    rows.extend(labels.into_iter().enumerate().map(|(index, label)| {
        let cols = columns(&label);
        (
            Rect {
                x: (width - cols) / 2,
                y: inset + index as u16,
                width: cols,
                height: 1,
            },
            label,
            false,
        )
    }));
    let title = Rect {
        x: inset,
        y: inset,
        width: width - 2 * inset,
        height: heading_rows as u16,
    };
    Some((outer, rows, title))
}

/// Centers a rectangle after constraining its dimensions to the screen.
pub fn centered(screen: Size, width: u16, height: u16) -> Rect {
    let width = width.min(screen.cols);
    let height = height.min(screen.rows);
    Rect {
        x: (screen.cols - width) / 2,
        y: (screen.rows - height) / 2,
        width,
        height,
    }
}

/// Prefer the area right of the sidebar. On tiny screens use a band strictly
/// above/below the `anchor` rows; never hide the item which explains the popup.
/// No usable band means no popup, rather than an out-of-bounds/opaque screen.
pub fn beside(
    screen: Size,
    sidebar_width: u16,
    anchor: Range<u16>,
    width: u16,
    height: u16,
) -> Option<Rect> {
    if screen.cols == 0
        || screen.rows == 0
        || width == 0
        || height == 0
        || anchor.is_empty()
        || anchor.start >= screen.rows
    {
        return None;
    }
    let x = sidebar_width.min(screen.cols);
    let available = screen.cols - x;
    if available >= 4 {
        let height = height.min(screen.rows);
        return Some(Rect {
            x,
            y: anchor.start.min(screen.rows - height),
            width: width.min(available),
            height,
        });
    }
    let end = anchor.end.min(screen.rows);
    let below = screen.rows - end;
    let above = anchor.start;
    let (y, available) = if below >= above {
        (end, below)
    } else {
        (0, above)
    };
    if available == 0 {
        return None;
    }
    let height = height.min(available);
    let y = if below >= above { y } else { above - height };
    Some(Rect {
        x: 0,
        y,
        width: width.min(screen.cols),
        height,
    })
}

/// At less than 3x3, omit decoration and give every available cell to content.
pub fn content(size: Size) -> Rect {
    content_cells(size.cols, size.rows)
}

pub(crate) fn content_cells(cols: u16, rows: u16) -> Rect {
    let rim = u16::from(cols >= 3 && rows >= 3);
    Rect {
        x: rim,
        y: rim,
        width: cols - 2 * rim,
        height: rows - 2 * rim,
    }
}

/// Shared panel/border styling geometry, matching the tiny-window decoration
/// policy of `content` and `border_rows`. Product title/hint spans layer above it.
pub fn theme_spans(size: Size) -> [RoleSpan; 5] {
    let panel = RoleSpan {
        rect: Rect {
            x: 0,
            y: 0,
            width: size.cols,
            height: size.rows,
        },
        role: Role::Panel,
    };
    if size.cols < 3 || size.rows < 3 {
        return [
            panel,
            RoleSpan {
                rect: Rect::default(),
                role: Role::Border,
            },
            RoleSpan {
                rect: Rect::default(),
                role: Role::Border,
            },
            RoleSpan {
                rect: Rect::default(),
                role: Role::Border,
            },
            RoleSpan {
                rect: Rect::default(),
                role: Role::Border,
            },
        ];
    }
    [
        panel,
        RoleSpan {
            rect: Rect {
                x: 0,
                y: 0,
                width: size.cols,
                height: 1,
            },
            role: Role::Border,
        },
        RoleSpan {
            rect: Rect {
                x: 0,
                y: size.rows - 1,
                width: size.cols,
                height: 1,
            },
            role: Role::Border,
        },
        RoleSpan {
            rect: Rect {
                x: 0,
                y: 1,
                width: 1,
                height: size.rows - 2,
            },
            role: Role::Border,
        },
        RoleSpan {
            rect: Rect {
                x: size.cols - 1,
                y: 1,
                width: 1,
                height: size.rows - 2,
            },
            role: Role::Border,
        },
    ]
}

/// Shared pane-frame roles for plain presentation. Focused panes color the full
/// outline; hovered panes color only their four corners.
pub fn pane_theme_spans(size: Size, chrome: PaneChrome) -> [RoleSpan; 9] {
    let [panel, top, bottom, left, right] = theme_spans(size);
    let empty = RoleSpan {
        rect: Rect::default(),
        role: Role::Border,
    };
    if size.cols < 3 || size.rows < 3 {
        return [panel, top, bottom, left, right, empty, empty, empty, empty];
    }
    let edge = if chrome == PaneChrome::Focused {
        Role::FocusedBorder
    } else {
        Role::Border
    };
    let corner = match chrome {
        PaneChrome::Normal => Role::Border,
        PaneChrome::Hovered => Role::HoverBorder,
        PaneChrome::Focused => Role::FocusedBorder,
    };
    let [top, bottom, left, right] = [top, bottom, left, right].map(|mut span| {
        span.role = edge;
        span
    });
    let right_edge = size.cols - 1;
    let bottom_edge = size.rows - 1;
    [
        panel,
        top,
        bottom,
        left,
        right,
        RoleSpan {
            rect: Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            role: corner,
        },
        RoleSpan {
            rect: Rect {
                x: right_edge,
                y: 0,
                width: 1,
                height: 1,
            },
            role: corner,
        },
        RoleSpan {
            rect: Rect {
                x: 0,
                y: bottom_edge,
                width: 1,
                height: 1,
            },
            role: corner,
        },
        RoleSpan {
            rect: Rect {
                x: right_edge,
                y: bottom_edge,
                width: 1,
                height: 1,
            },
            role: corner,
        },
    ]
}

fn append_perimeter_rows(rect: Rect, corners: (char, char, char, char), out: &mut Vec<TextLine>) {
    if rect.width < 3 || rect.height < 3 {
        return;
    }
    let (tl, tr, bl, br) = corners;
    let middle = "─".repeat(usize::from(rect.width - 2));
    let right = rect.x + rect.width - 1;
    let bottom = rect.y + rect.height - 1;
    let mut add = |x, y, width, label| {
        out.push((
            Rect {
                x,
                y,
                width,
                height: 1,
            },
            label,
            false,
        ))
    };
    add(rect.x, rect.y, rect.width, format!("{tl}{middle}{tr}"));
    add(rect.x, bottom, rect.width, format!("{bl}{middle}{br}"));
    for y in rect.y + 1..bottom {
        add(rect.x, y, 1, "│".into());
        add(right, y, 1, "│".into());
    }
}

/// Bounded local-coordinate rows suitable for retained UiSurface painting.
pub fn border_rows(size: Size, title: &str, border: Border) -> Vec<TextLine> {
    if size.cols < 3 || size.rows < 3 {
        return Vec::new();
    }
    let mut rows = Vec::with_capacity(usize::from(size.rows) + 1);
    append_perimeter_rows(
        Rect {
            x: 0,
            y: 0,
            width: size.cols,
            height: size.rows,
        },
        border.corners(),
        &mut rows,
    );
    append_title(&mut rows, size, title);
    rows
}

fn append_title(rows: &mut Vec<TextLine>, size: Size, title: &str) {
    if !title.is_empty() {
        let rect = Rect {
            x: 1,
            y: 0,
            width: size.cols - 2,
            height: 1,
        };
        let title = fit(title, rect.width);
        if !title.is_empty() {
            rows.push((rect, title, false));
        }
    }
}

/// Append pane border glyph rows for tiled windows whose perimeters share cells.
/// Ordinary and focused borders use rounded corners; focused panes own shared
/// cells and hovered panes add passive heavy corner brackets. This function
/// emits glyphs only; pair it with [`pane_theme_spans`] for semantic coloring.
/// Rectangles must lie within `size`; bodies must not overlap.
pub fn pane_border_rows(size: Size, panes: &[(Rect, PaneChrome)], out: &mut Vec<TextLine>) {
    let fits = |rect: &Rect| {
        rect.width >= 3
            && rect.height >= 3
            && u32::from(rect.x) + u32::from(rect.width) <= u32::from(size.cols)
            && u32::from(rect.y) + u32::from(rect.height) <= u32::from(size.rows)
    };
    let valid = |chrome: PaneChrome| {
        panes
            .iter()
            .copied()
            .filter(move |(rect, state)| *state == chrome && fits(rect))
    };
    for (rect, chrome) in valid(PaneChrome::Normal)
        .chain(valid(PaneChrome::Hovered))
        .chain(valid(PaneChrome::Focused))
    {
        let corners = match chrome {
            PaneChrome::Normal | PaneChrome::Focused => Border::Rounded.corners(),
            PaneChrome::Hovered => ('┏', '┓', '┗', '┛'),
        };
        append_perimeter_rows(rect, corners, out);
    }
    let inactive = || {
        panes
            .iter()
            .filter(|(rect, state)| *state == PaneChrome::Normal && fits(rect))
            .map(|(rect, _)| *rect)
    };
    let focused: Vec<Rect> = panes
        .iter()
        .filter(|(rect, state)| *state == PaneChrome::Focused && fits(rect))
        .map(|(rect, _)| *rect)
        .collect();
    let hovered_corners: Vec<(u16, u16)> = panes
        .iter()
        .filter(|(rect, state)| *state == PaneChrome::Hovered && fits(rect))
        .flat_map(|(rect, _)| {
            [
                (rect.y, rect.x),
                (rect.y, rect.x + rect.width - 1),
                (rect.y + rect.height - 1, rect.x),
                (rect.y + rect.height - 1, rect.x + rect.width - 1),
            ]
        })
        .collect();
    let mut junctions: Vec<_> = inactive()
        .flat_map(|rect| {
            let right = rect.x + rect.width - 1;
            let bottom = rect.y + rect.height - 1;
            [
                (rect.y, rect.x),
                (rect.y, right),
                (bottom, rect.x),
                (bottom, right),
            ]
        })
        .collect();
    junctions.sort_unstable();
    junctions.dedup();
    for (y, x) in junctions {
        if focused.iter().any(|rect| rect.contains(x, y)) || hovered_corners.contains(&(y, x)) {
            continue;
        }
        let mask = panes
            .iter()
            .filter(|(rect, state)| *state != PaneChrome::Focused && fits(rect))
            .fold(0, |mask, (rect, _)| {
                let right = rect.x + rect.width - 1;
                let bottom = rect.y + rect.height - 1;
                if x < rect.x || x > right || y < rect.y || y > bottom {
                    return mask;
                }
                let vertical = x == rect.x || x == right;
                let horizontal = y == rect.y || y == bottom;
                mask | u8::from(vertical && y > rect.y)
                    | (u8::from(vertical && y < bottom) << 1)
                    | (u8::from(horizontal && x > rect.x) << 2)
                    | (u8::from(horizontal && x < right) << 3)
            });
        if mask.count_ones() >= 3 {
            out.push((
                Rect {
                    x,
                    y,
                    width: 1,
                    height: 1,
                },
                edge_glyph(mask, '│').to_string(),
                false,
            ));
        }
    }
}

/// Single-row badge identifying a zoomed pane on its top border.
///
/// `pane` is the pane's outer rectangle in screen cells. Returns the absolute
/// label rectangle and label text, or `None` when the frame has no top rim or
/// is narrower than six cells (four interior cells).
pub fn zoom_label(pane: Rect) -> Option<(Rect, &'static str)> {
    if pane.width < 3 || pane.height < 3 {
        return None;
    }
    let interior = pane.width - 2;
    let label = if interior >= 6 {
        " ZOOM "
    } else if interior >= 4 {
        "ZOOM"
    } else {
        return None;
    };
    let width = u16::try_from(crate::text_width(label)).ok()?;
    Some((
        Rect {
            x: pane.x + 1,
            y: pane.y,
            width,
            height: 1,
        },
        label,
    ))
}

/// Decorate an existing local frame, preserving its content and cursor state.
pub fn decorate(frame: &mut Frame, title: &str, border: Border) -> Rect {
    for (rect, label, selected) in border_rows(frame.size, title, border) {
        text(frame, rect.x, rect.y, &label, selected);
    }
    content(frame.size)
}

/// Yield junction glyphs to layer over a surrounding single-cell outline.
/// `rules` are content-local; tiny windows without a rim yield no rows.
pub fn separator_rows(
    content: Rect,
    rules: impl IntoIterator<Item = Rect>,
) -> impl Iterator<Item = TextLine> {
    rules
        .into_iter()
        .filter(move |_| content.x != 0 && content.y != 0)
        .flat_map(move |rule| {
            let junctions = if rule.height == 1 && rule.width > 1 {
                let y = content.y + rule.y;
                Some([(content.x - 1, y, "├"), (content.x + content.width, y, "┤")])
            } else if rule.width == 1 && rule.height > 0 {
                let x = content.x + rule.x;
                let top = content.y + rule.y;
                Some([(x, top - 1, "┬"), (x, content.y + content.height, "┴")])
            } else {
                None
            };
            junctions.into_iter().flatten()
        })
        .map(|(x, y, glyph)| {
            (
                Rect {
                    x,
                    y,
                    width: 1,
                    height: 1,
                },
                glyph.to_owned(),
                false,
            )
        })
}

/// Paint connected, single-cell edge strips into an existing root-sized frame.
/// The caller owns clearing/caching the frame and projecting only the strips;
/// unrelated cells, resources and cursor state are unchanged. No palette or
/// terminal capability policy is imposed here.
///
/// Connection rules adapted from bkpr-zellij d7b40a37, tab/resize_feedback.rs.
///
/// MIT License
/// Copyright (c) 2020 Zellij contributors
///
/// Permission is hereby granted, free of charge, to any person obtaining a copy
/// of this software and associated documentation files (the "Software"), to deal
/// in the Software without restriction, including without limitation the rights
/// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
/// copies of the Software, and to permit persons to whom the Software is
/// furnished to do so, subject to the following conditions:
///
/// The above copyright notice and this permission notice shall be included in all
/// copies or substantial portions of the Software.
///
/// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
/// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
/// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
/// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
/// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
/// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
/// SOFTWARE.
pub fn paint_edge_feedback(frame: &mut Frame, segments: &[Rect], style: &Style) {
    let size = frame.size;
    // Query the small strip list directly instead of allocating a second canvas
    // or a per-cell map alongside the caller's retained frame.
    let axes = |x: u16, y: u16| {
        if x >= size.cols || y >= size.rows {
            return 0;
        }
        segments
            .iter()
            .filter(|s| s.contains(x, y))
            .fold(0, |axes, s| axes | if s.width == 1 { 1 } else { 2 })
    };
    for segment in segments {
        for y in segment.y..segment.y.saturating_add(segment.height).min(size.rows) {
            let Some(row) = frame.rows.get_mut(usize::from(y)) else {
                continue;
            };
            for x in segment.x..segment.x.saturating_add(segment.width).min(size.cols) {
                let Some(cell) = row.cells.get_mut(usize::from(x)) else {
                    continue;
                };
                let own = axes(x, y);
                let mut connections = 0;
                // Adjacent endpoints connect even when normalization places
                // them beside, rather than directly on, a crossing strip.
                for (neighbor, axis, bit) in [
                    (y.checked_sub(1).map(|y| (x, y)), 1, 1),
                    (y.checked_add(1).map(|y| (x, y)), 1, 2),
                    (x.checked_sub(1).map(|x| (x, y)), 2, 4),
                    (x.checked_add(1).map(|x| (x, y)), 2, 8),
                ] {
                    if let Some((nx, ny)) = neighbor {
                        let other = axes(nx, ny);
                        if other != 0 && (own | other) & axis != 0 {
                            connections |= bit;
                        }
                    }
                }
                let glyph = edge_glyph(connections, if own == 2 { '─' } else { '│' });
                cell.text.clear();
                cell.text.push(glyph);
                cell.width = 1;
                cell.style.clone_from(style);
                cell.hyperlink = None;
            }
        }
    }
}

fn edge_glyph(connections: u8, fallback: char) -> char {
    match connections {
        5 => '┘',
        9 => '└',
        6 => '┐',
        10 => '┌',
        7 => '┤',
        11 => '├',
        13 => '┴',
        14 => '┬',
        15 => '┼',
        4 | 8 | 12 => '─',
        1..=3 => '│',
        _ => fallback,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn popup_keeps_a_visible_edge_when_the_fill_cannot_separate_it() {
        let fill = ColorSource::Rgb([32; 3]);
        let size = size(12, 4);
        for backdrop in [ColorSource::Default, ColorSource::Rgb([33; 3])] {
            let rows = PopupRim::between(fill, backdrop).rows(size, "Menu");
            assert!(rows.iter().any(|(_, text, _)| text.starts_with('╭')));
        }
        let rows = PopupRim::between(fill, ColorSource::Rgb([72; 3])).rows(size, "Menu");
        let [(title, text, _)] = rows.as_slice() else {
            panic!("the title should be the only glyphs on the rim");
        };
        assert_eq!((title.x, title.y, text.as_str()), (1, 0, "Menu"));
    }

    #[test]
    fn pane_borders_join_and_emphasized_panes_own_shared_cells() {
        use PaneChrome::{Focused, Hovered, Normal};
        let size = Size {
            cols: 9,
            rows: 9,
            cell_width: 8,
            cell_height: 16,
        };
        let tile = |x, y| Rect {
            x,
            y,
            width: 5,
            height: 5,
        };
        let panes = [tile(0, 0), tile(4, 0), tile(0, 4), tile(4, 4)];
        let mut surface = crate::UiSurface::new(size);
        let mut paint = |states: &[(Rect, PaneChrome)], expected: &[(usize, usize, &str)]| {
            let mut rows = Vec::new();
            pane_border_rows(size, states, &mut rows);
            surface.paint(size, rows, None);
            for &(x, y, glyph) in expected {
                assert_eq!(
                    surface.frame.rows[y].cells[x].text.as_str(),
                    glyph,
                    "{x},{y}"
                );
            }
        };
        let normal: Vec<_> = panes.iter().map(|&rect| (rect, Normal)).collect();
        paint(
            &normal,
            &[
                (4, 0, "┬"),
                (0, 4, "├"),
                (8, 4, "┤"),
                (4, 8, "┴"),
                (4, 4, "┼"),
            ],
        );
        let focused: Vec<_> = std::iter::once((panes[0], Focused))
            .chain(panes[1..].iter().map(|&rect| (rect, Normal)))
            .collect();
        paint(
            &focused,
            &[
                (0, 0, "╭"),
                (4, 0, "╮"),
                (0, 4, "╰"),
                (4, 4, "╯"),
                (2, 0, "─"),
                (0, 2, "│"),
                (8, 0, "╮"),
                (0, 8, "╰"),
                (8, 8, "╯"),
                (8, 4, "┤"),
                (4, 8, "┴"),
            ],
        );
        let hovered: Vec<_> = std::iter::once((panes[1], Hovered))
            .chain(
                panes
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != 1)
                    .map(|(_, &rect)| (rect, Normal)),
            )
            .collect();
        paint(
            &hovered,
            &[
                (4, 0, "┏"),
                (8, 0, "┓"),
                (4, 4, "┗"),
                (8, 4, "┛"),
                (6, 0, "─"),
                (8, 2, "│"),
                (4, 2, "│"),
                (4, 8, "┴"),
            ],
        );
        let hovered_focus: Vec<_> = panes
            .iter()
            .enumerate()
            .map(|(index, &rect)| {
                (
                    rect,
                    if index == 0 {
                        Focused
                    } else if index == 1 {
                        Hovered
                    } else {
                        Normal
                    },
                )
            })
            .collect();
        paint(
            &hovered_focus,
            &[
                (0, 0, "╭"),
                (4, 0, "╮"),
                (0, 4, "╰"),
                (4, 4, "╯"),
                (8, 0, "┓"),
                (8, 4, "┛"),
            ],
        );
        for (single, split, glyph) in [
            (
                Rect {
                    width: 9,
                    ..panes[0]
                },
                [panes[2], panes[3]],
                "┬",
            ),
            (
                Rect {
                    width: 9,
                    ..panes[2]
                },
                [panes[0], panes[1]],
                "┴",
            ),
            (
                Rect {
                    height: 9,
                    ..panes[0]
                },
                [panes[1], panes[3]],
                "├",
            ),
            (
                Rect {
                    height: 9,
                    ..panes[1]
                },
                [panes[0], panes[2]],
                "┤",
            ),
        ] {
            let states = [(single, Normal), (split[0], Normal), (split[1], Normal)];
            paint(&states, &[(4, 4, glyph)]);
            let hovered_states = [(single, Hovered), (split[0], Normal), (split[1], Normal)];
            paint(&hovered_states, &[(4, 4, glyph)]);
        }
    }

    #[test]
    fn pane_theme_spans_color_full_focus_and_corner_only_hover() {
        let size = Size {
            cols: 12,
            rows: 8,
            cell_width: 8,
            cell_height: 16,
        };
        let normal = pane_theme_spans(size, PaneChrome::Normal);
        assert_eq!(normal[0].role, Role::Panel);
        assert!(normal[1..].iter().all(|span| span.role == Role::Border));
        let hovered = pane_theme_spans(size, PaneChrome::Hovered);
        assert!(hovered[1..5].iter().all(|span| span.role == Role::Border));
        assert!(
            hovered[5..]
                .iter()
                .all(|span| span.role == Role::HoverBorder)
        );
        assert_eq!(
            hovered[5].rect,
            Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1
            }
        );
        assert_eq!(
            hovered[8].rect,
            Rect {
                x: 11,
                y: 7,
                width: 1,
                height: 1
            }
        );
        let focused = pane_theme_spans(size, PaneChrome::Focused);
        assert!(
            focused[1..]
                .iter()
                .all(|span| span.role == Role::FocusedBorder)
        );
        let tiny = pane_theme_spans(
            Size {
                cols: 2,
                rows: 2,
                cell_width: 8,
                cell_height: 16,
            },
            PaneChrome::Hovered,
        );
        assert!(tiny[1..].iter().all(|span| span.rect == Rect::default()));
    }

    #[test]
    fn notice_rows_wrap_whole_graphemes_and_degrade_inside_tiny_areas() {
        let size = Size {
            cols: 7,
            rows: 5,
            cell_width: 9,
            cell_height: 18,
        };
        let area = Rect {
            x: 4,
            y: 3,
            width: 7,
            height: 5,
        };
        let (outer, rows, title) =
            notice_rows(area, size, "Error", ["界 👩‍💻e\u{301}"].into_iter(), true).unwrap();
        assert_eq!(outer, area);
        assert_eq!((title.x, title.y, title.width), (1, 1, 5));
        assert!(rows.iter().any(|(_, text, _)| text == "╭─────╮"));
        assert!(rows.iter().any(|(_, text, _)| text == "界"));
        assert!(rows.iter().any(|(_, text, _)| text == "👩‍💻e\u{301}"));
        assert!(rows.iter().all(|(rect, text, _)| {
            rect.x + rect.width <= outer.width
                && rect.y < outer.height
                && crate::text_width(text) <= usize::from(rect.width)
        }));

        let (_, rows, title) =
            notice_rows(area, size, "Offline now", ["body"].into_iter(), true).unwrap();
        assert_eq!(title.height, 3);
        assert!(rows.iter().any(|(_, text, _)| text == "now"));
        assert!(!rows.iter().any(|(_, text, _)| text == "body"));

        let tiny = Rect {
            width: 2,
            height: 1,
            ..area
        };
        let (outer, rows, _) =
            notice_rows(tiny, size, "👩‍💻x", ["omitted"].into_iter(), true).unwrap();
        assert_eq!(outer, tiny);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, "👩‍💻");
    }

    #[test]
    fn compact_separators_connect_to_both_rounded_edges_and_each_other() {
        let size = Size {
            cols: 22,
            rows: 10,
            cell_width: 9,
            cell_height: 18,
        };
        let mut surface = crate::UiSurface::new(size);
        let content = content(size);
        let horizontal = Rect {
            x: 0,
            y: 2,
            width: content.width,
            height: 1,
        };
        let vertical = Rect {
            x: 8,
            y: 3,
            width: 1,
            height: content.height - 3,
        };
        let mut rows = PopupRim::Outline.rows(size, "");
        rows.push((
            Rect {
                x: content.x,
                y: content.y + horizontal.y,
                ..horizontal
            },
            "─".repeat(usize::from(horizontal.width)),
            false,
        ));
        rows.extend((vertical.y..vertical.y + vertical.height).map(|y| {
            (
                Rect {
                    x: content.x + vertical.x,
                    y: content.y + y,
                    height: 1,
                    ..vertical
                },
                "│".to_owned(),
                false,
            )
        }));
        rows.extend(separator_rows(content, [horizontal, vertical]));
        surface.paint(size, rows, None);
        let glyph = |x: usize, y: usize| surface.frame.rows[y].cells[x].text.as_str();
        assert_eq!(glyph(0, 0), "╭");
        assert_eq!(glyph(21, 0), "╮");
        assert_eq!(glyph(0, 9), "╰");
        assert_eq!(glyph(21, 9), "╯");
        assert_eq!(glyph(0, 3), "├");
        assert_eq!(glyph(21, 3), "┤");
        assert_eq!(glyph(9, 3), "┬");
        assert_eq!(glyph(9, 9), "┴");
        assert!((1..21).all(|x| glyph(x, 3) == if x == 9 { "┬" } else { "─" }));

        surface.paint(size, PopupRim::Outline.rows(size, ""), None);
        assert_eq!(surface.frame.rows[3].cells[0].text, "│");
        assert_eq!(surface.frame.rows[9].cells[9].text, "─");
    }

    use super::*;
    fn size(cols: u16, rows: u16) -> Size {
        Size {
            cols,
            rows,
            cell_width: 0,
            cell_height: 0,
        }
    }
    #[test]
    fn edge_feedback_connects_crossings_corners_tees_and_adjacent_endpoints() {
        let vertical = Rect {
            x: 2,
            y: 0,
            width: 1,
            height: 5,
        };
        let horizontal = Rect {
            x: 0,
            y: 2,
            width: 5,
            height: 1,
        };
        for (v, h, expected) in [
            (vertical, horizontal, "┼"),
            (
                vertical,
                Rect {
                    x: 2,
                    width: 3,
                    ..horizontal
                },
                "├",
            ),
            (
                vertical,
                Rect {
                    width: 3,
                    ..horizontal
                },
                "┤",
            ),
            (
                Rect {
                    height: 3,
                    ..vertical
                },
                horizontal,
                "┴",
            ),
            (
                Rect {
                    y: 2,
                    height: 3,
                    ..vertical
                },
                horizontal,
                "┬",
            ),
            (
                Rect {
                    y: 2,
                    height: 3,
                    ..vertical
                },
                Rect {
                    x: 2,
                    width: 3,
                    ..horizontal
                },
                "┌",
            ),
            (
                Rect {
                    y: 2,
                    height: 3,
                    ..vertical
                },
                Rect {
                    width: 3,
                    ..horizontal
                },
                "┐",
            ),
            (
                Rect {
                    height: 3,
                    ..vertical
                },
                Rect {
                    x: 2,
                    width: 3,
                    ..horizontal
                },
                "└",
            ),
            (
                Rect {
                    height: 3,
                    ..vertical
                },
                Rect {
                    width: 3,
                    ..horizontal
                },
                "┘",
            ),
            (
                vertical,
                Rect {
                    x: 3,
                    width: 2,
                    ..horizontal
                },
                "├",
            ),
        ] {
            let mut frame = crate::blank(size(5, 5));
            let style = crate::default_style();
            paint_edge_feedback(&mut frame, &[v, h], &style);
            assert_eq!(frame.rows[2].cells[2].text, expected);
        }
    }

    #[test]
    fn edge_feedback_clips_overflow_and_retains_unrelated_cells_cursor_and_style_policy() {
        let mut frame = crate::blank(size(5, 3));
        text(&mut frame, 0, 0, "keep", false);
        frame.cursor.visible = true;
        let cursor = frame.cursor.clone();
        let untouched = frame.rows[0].clone();
        let mut style = crate::default_style();
        style.foreground_source = bkpr_protocol::ColorSource::Palette(6);
        style.background_source = bkpr_protocol::ColorSource::Rgb([20, 30, 40]);
        style.background = [20, 30, 40];
        style.bold = true;
        let segments = [
            Rect {
                x: 4,
                y: 1,
                width: 1,
                height: u16::MAX,
            },
            Rect {
                x: 0,
                y: 2,
                width: u16::MAX,
                height: 1,
            },
            Rect {
                x: u16::MAX,
                y: u16::MAX,
                width: u16::MAX,
                height: u16::MAX,
            },
            Rect {
                x: 1,
                y: 1,
                width: 0,
                height: 1,
            },
        ];
        paint_edge_feedback(&mut frame, &segments, &style);
        assert_eq!(frame.rows[0], untouched);
        assert_eq!(frame.rows[1].cells[0].text, " ");
        assert_eq!(frame.rows[2].cells[4].text, "┘");
        assert_eq!(frame.rows[2].cells[4].style, style);
        assert_eq!(frame.cursor, cursor);
        let cells = frame.rows[2].cells.as_ptr();
        let glyph = frame.rows[2].cells[4].text.as_ptr();
        paint_edge_feedback(&mut frame, &segments, &style);
        assert_eq!(frame.rows[2].cells.as_ptr(), cells);
        assert_eq!(frame.rows[2].cells[4].text.as_ptr(), glyph);
        // Resource-only and incompletely populated frames remain safe.
        frame.rows.truncate(1);
        paint_edge_feedback(&mut frame, &segments, &style);
        paint_edge_feedback(&mut crate::graphics_frame(size(5, 3)), &segments, &style);
    }
    #[test]
    fn title_clipping_keeps_wide_and_combining_glyphs() {
        assert_eq!(fit("界e\u{301}x", 3), "界e\u{301}");
        assert_eq!(fit("界", 1), "");
        assert_eq!(fit("a\u{1b}[31m", 1), "a");
        assert_eq!(fit("\u{301}a", 1), "a");
        for glyph in ["👩‍💻", "✈\u{fe0f}", "🇫🇷"] {
            assert_eq!(fit(glyph, 0), "");
            assert_eq!(fit(glyph, 1), "");
            assert_eq!(fit(&format!("{glyph}x"), 2), glyph);
            assert_eq!(fit(&format!("{glyph}x"), 3), format!("{glyph}x"));
        }
        assert_eq!(fit("👩\x1b\u{200d}💻x", 2), "👩‍💻");
        assert_eq!(fit("👩\u{202e}\u{200d}💻x", 2), "👩‍💻");
        assert_eq!(fit("👩\u{10eeee}\u{200d}💻x", 2), "👩‍💻");
    }
    #[test]
    fn placement_does_not_occlude_sidebar_or_source_row_when_possible() {
        let right = beside(size(80, 24), 25, 23..24, 60, 15).unwrap();
        assert_eq!(
            right,
            Rect {
                x: 25,
                y: 9,
                width: 55,
                height: 15
            }
        );
        let below = beside(size(10, 5), 10, 1..2, 50, 10).unwrap();
        assert_eq!(
            below,
            Rect {
                x: 0,
                y: 2,
                width: 10,
                height: 3
            }
        );
        assert!(!below.contains(0, 1));
        assert_eq!(beside(size(1, 1), 1, 0..1, 10, 10), None);
        // An item of several rows stays visible as a whole.
        let rows = |anchor| beside(size(10, 8), 10, anchor, 50, 10).map(|r| r.y..r.y + r.height);
        assert_eq!(rows(2..4), Some(4..8));
        assert_eq!(rows(5..7), Some(0..5));
        assert_eq!(rows(3..12), Some(0..3));
        assert_eq!(rows(0..8), None);
    }
    #[test]
    fn zoom_label_uses_the_top_rim_and_omits_tiny_frames() {
        let pane = Rect {
            x: 4,
            y: 2,
            width: 20,
            height: 8,
        };
        assert_eq!(
            zoom_label(pane),
            Some((
                Rect {
                    x: 5,
                    y: 2,
                    width: 6,
                    height: 1
                },
                " ZOOM "
            ))
        );
        assert_eq!(zoom_label(Rect { width: 6, ..pane }).unwrap().1, "ZOOM");
        assert!(zoom_label(Rect { width: 5, ..pane }).is_none());
        assert!(zoom_label(Rect { height: 2, ..pane }).is_none());
    }

    #[test]
    fn minimal_frames_have_no_border_or_lost_content() {
        assert!(border_rows(size(2, 8), "title", Border::Rounded).is_empty());
        assert_eq!(
            content(size(2, 8)),
            Rect {
                x: 0,
                y: 0,
                width: 2,
                height: 8
            }
        );
    }
    #[test]
    fn fitted_caption_elides_whole_graphemes_and_drops_invisible_leading_metadata() {
        let value = "\u{202e}\u{301}👩‍💻e\u{301}終";
        for (columns, expected) in [
            (0, ""),
            (1, "…"),
            (3, "👩‍💻…"),
            (4, "👩‍💻e\u{301}…"),
            (5, "👩‍💻e\u{301}終"),
        ] {
            let fitted = FittedCaption::fit(value, columns);
            let mut label = String::new();
            fitted.push_to(&mut label);
            assert_eq!(label, expected);
            assert_eq!(usize::from(fitted.width), crate::text_width(expected));
        }
    }

    #[test]
    fn suffix_fit_keeps_grapheme_summed_output_within_requested_cells() {
        for (value, width) in [("لا", 1), ("aلا", 2), ("abcلا", 3)] {
            let fitted = fit_end(value, width);
            assert!(
                crate::text_width(&fitted) <= usize::from(width),
                "{value:?} -> {fitted:?} exceeds {width}"
            );
        }
    }
}
