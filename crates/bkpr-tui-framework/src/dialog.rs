//! Shared content-fitted modal form composition: title, labeled inputs,
//! wrapped text/status, suggestion slot and dialog choices.
//!
//! The caller owns the outer window frame, pointer coordinates and control
//! materials. This component owns content margins, wrapping, field/choice
//! geometry, semantic text roles, cursor placement and content-fit sizing.

use crate::button::{self, Button, Choice, ChoiceLabels, ChoiceRow};
use crate::form::input_line;
use crate::window::{TextLine, wrap_cells};
use crate::{Rect, Role, RoleSpan, TextInput, Theme, UiSurface, text_width};
use bkpr_protocol::{Cursor, CursorShape, Frame, Size};
use std::borrow::Cow;

fn add_line(
    lines: &mut Vec<TextLine>,
    spans: &mut Vec<RoleSpan>,
    rect: Rect,
    text: String,
    role: Role,
) {
    if rect.width > 0 && rect.height > 0 {
        lines.push((rect, text, false));
        spans.push(RoleSpan { rect, role });
    }
}

/// Graphical control face requested from the caller's material provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Face {
    /// Recessed single-row field face; focus selects the emphasized material.
    Field {
        /// Whether the field owns the visible editing cursor.
        focused: bool,
    },
    /// Dialog action button face with its pointer state and semantic choice.
    Choice {
        /// Current pointer state of the button.
        state: button::State,
        /// Cancel or affirmative action being painted.
        choice: Choice,
    },
}

/// One logical row in a dialog body. Labels and text wrap to the dialog width.
pub enum Row<'a> {
    /// Label followed by one shared single-row text input.
    Field {
        /// Label above the input; an empty label omits the label row.
        label: Cow<'a, str>,
        /// Input value and visible viewport state.
        input: &'a TextInput,
        /// Whether this field owns the editing cursor.
        focused: bool,
        /// Whether the field accepts input; disabled fields use muted text.
        enabled: bool,
    },
    /// Wrapped body text with a semantic role.
    Text {
        /// Text content; wrapped by terminal cell width.
        text: Cow<'a, str>,
        /// Semantic role applied to every wrapped row.
        role: Role,
    },
    /// One row of vertical separation.
    Gap,
    /// Space reserved for an externally painted list such as `SearchList`.
    Suggestions {
        /// Number of list rows requested.
        rows: u16,
        /// Preferred interior width of the externally painted list content.
        width: u16,
    },
}

struct StatusLine<'a> {
    text: Cow<'a, str>,
    role: Role,
}

/// A shared dialog composition measured and painted in content-area coordinates.
pub struct Dialog<'a> {
    title: Cow<'a, str>,
    title_role: Role,
    rows: Vec<Row<'a>>,
    status: Option<StatusLine<'a>>,
    notices: Vec<StatusLine<'a>>,
    choices: Option<ChoiceLabels>,
}

/// Content-local dialog geometry derived for one concrete content area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    size: Size,
    inner: Rect,
    title: Rect,
    body: Rect,
    status: Rect,
    suggestions: Rect,
    choice_body: Option<Rect>,
    complete: bool,
    omit_gaps: bool,
    omit_title: bool,
    row_start: usize,
    priority_visible: bool,
}

impl Layout {
    /// Content area dimensions used for this layout.
    pub fn size(&self) -> Size {
        self.size
    }

    /// Padded interior bounds shared by the title, body and status rows.
    pub fn inner(&self) -> Rect {
        self.inner
    }

    /// Title bounds; its height is the number of wrapped title rows.
    pub fn title(&self) -> Rect {
        self.title
    }

    /// Body rows viewport between the title and any status/actions.
    pub fn body(&self) -> Rect {
        self.body
    }

    /// Status bounds above the action row; height is wrapped status rows.
    pub fn status(&self) -> Rect {
        self.status
    }

    /// Reserved suggestion-slot bounds, or `None` when absent or clipped out.
    pub fn suggestions(&self) -> Option<Rect> {
        (self.suggestions.width > 0 && self.suggestions.height > 0).then_some(self.suggestions)
    }

    /// Button row bounds in content-local coordinates, or `None` when actions are absent or clipped.
    pub fn choices(&self) -> Option<Rect> {
        self.choice_body.map(|body| Rect {
            x: 0,
            y: body.height.saturating_sub(1),
            width: body.width,
            height: 1,
        })
    }

    /// Whether decorative vertical margins and gap rows were collapsed to fit.
    pub fn compact(&self) -> bool {
        self.omit_gaps
    }

    /// Whether every requested row, status line, suggestion row and action fits
    /// without clipping. Use for review-before-confirm requirements.
    pub fn complete(&self) -> bool {
        self.complete
    }
}

fn padding_x(cols: u16) -> u16 {
    u16::from(cols >= 6)
}

fn padding_y(rows: u16) -> u16 {
    u16::from(rows >= 5)
}

/// Interior width available to body rows for a dialog occupying `cols` cells.
///
/// The dialog reserves one cell per side when the area is wide enough. Callers
/// may use this to wrap externally supplied scrollable body lines consistently.
pub fn body_width(cols: u16) -> u16 {
    cols.saturating_sub(2 * padding_x(cols))
}

fn wrapped_count(text: &str, width: u16) -> u16 {
    if width == 0 {
        return 0;
    }
    u16::try_from(wrap_cells(text, width).count()).unwrap_or(u16::MAX)
}

fn cols_u16(text: &str) -> u16 {
    u16::try_from(text_width(text)).unwrap_or(u16::MAX)
}

fn field_width(input: &TextInput) -> u16 {
    const MIN_FIELD_WIDTH: u16 = 28;
    cols_u16(&input.value)
        .saturating_add(4)
        .max(MIN_FIELD_WIDTH)
}

fn choice_width(labels: ChoiceLabels) -> u16 {
    let [cancel, affirm] = [labels.cancel, labels.affirm].map(|label| Button::new(label).width());
    cancel.saturating_add(affirm).saturating_add(1)
}

impl<'a> Dialog<'a> {
    /// Start an empty dialog with a title styled as [`Role::Title`].
    pub fn new(title: impl Into<Cow<'a, str>>) -> Self {
        Self {
            title: title.into(),
            title_role: Role::Title,
            rows: Vec::new(),
            status: None,
            notices: Vec::new(),
            choices: None,
        }
    }

    /// Override the title role, for example [`Role::Warning`] for destructive confirmations.
    pub fn title_role(mut self, role: Role) -> Self {
        self.title_role = role;
        self
    }

    /// Add a labeled single-row input using the shared form face and caret geometry.
    pub fn field(
        mut self,
        label: impl Into<Cow<'a, str>>,
        input: &'a TextInput,
        focused: bool,
        enabled: bool,
    ) -> Self {
        self.rows.push(Row::Field {
            label: label.into(),
            input,
            focused,
            enabled,
        });
        self
    }

    /// Add wrapped body text with a semantic role.
    pub fn text(mut self, text: impl Into<Cow<'a, str>>, role: Role) -> Self {
        self.rows.push(Row::Text {
            text: text.into(),
            role,
        });
        self
    }

    /// Add one blank body row.
    pub fn gap(mut self) -> Self {
        self.rows.push(Row::Gap);
        self
    }

    /// Reserve a content-fit slot for an externally painted suggestion list.
    pub fn suggestions(mut self, rows: u16, width: u16) -> Self {
        self.rows.push(Row::Suggestions { rows, width });
        self
    }

    /// Pin wrapped status/error text above the action row.
    pub fn status(mut self, text: impl Into<Cow<'a, str>>, role: Role) -> Self {
        self.status = Some(StatusLine {
            text: text.into(),
            role,
        });
        self
    }

    /// Pin additional wrapped notice/status text above the action row.
    pub fn notice(mut self, text: impl Into<Cow<'a, str>>, role: Role) -> Self {
        self.notices.push(StatusLine {
            text: text.into(),
            role,
        });
        self
    }

    /// Add shared [`ChoiceRow`] actions on the bottom interior row.
    pub fn choices(mut self, labels: ChoiceLabels) -> Self {
        self.choices = Some(labels);
        self
    }

    fn natural_width(&self) -> u16 {
        let mut width = cols_u16(&self.title);
        for row in &self.rows {
            let row_width = match row {
                Row::Field { label, input, .. } => cols_u16(label).max(field_width(input)),
                Row::Text { text, .. } => cols_u16(text),
                Row::Gap => 0,
                Row::Suggestions { width, .. } => *width,
            };
            width = width.max(row_width);
        }
        if let Some(status) = &self.status {
            width = width.max(cols_u16(&status.text));
        }
        for notice in &self.notices {
            width = width.max(cols_u16(&notice.text));
        }
        if let Some(choices) = self.choices {
            width = width.max(choice_width(choices));
        }
        width
    }

    fn flow_rows(&self, width: u16) -> u16 {
        if width == 0 {
            return 0;
        }
        let mut rows = wrapped_count(&self.title, width);
        for row in &self.rows {
            rows = rows.saturating_add(match row {
                Row::Field { label, .. } => wrapped_count(label, width).saturating_add(1),
                Row::Text { text, .. } => wrapped_count(text, width),
                Row::Gap => 1,
                Row::Suggestions { rows, .. } => *rows,
            });
        }
        if let Some(status) = &self.status {
            rows = rows.saturating_add(wrapped_count(&status.text, width));
        }
        for notice in &self.notices {
            rows = rows.saturating_add(wrapped_count(&notice.text, width));
        }
        if self.choices.is_some() {
            rows = rows.saturating_add(1);
        }
        rows
    }

    /// Desired content-area size, including dialog margins and clamped to `max`.
    ///
    /// Callers add their outer window frame separately. The returned `cols` is
    /// the raw content width including this component's horizontal margins.
    pub fn preferred_size(&self, max: Size) -> Size {
        if max.cols == 0 || max.rows == 0 {
            return Size {
                cols: 0,
                rows: 0,
                ..max
            };
        }
        let natural = self.natural_width();
        let width = if max.cols >= 6 {
            natural.saturating_add(2).min(max.cols)
        } else {
            natural.min(max.cols)
        };
        let rows = self.flow_rows(body_width(width));
        let height = if max.rows >= 5 && rows >= 3 {
            rows.saturating_add(2)
        } else {
            rows
        };
        Size {
            cols: width,
            rows: height.min(max.rows),
            ..max
        }
    }

    fn priority_row(&self) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| {
                matches!(
                    row,
                    Row::Field {
                        focused: true,
                        enabled: true,
                        ..
                    }
                )
            })
            .or_else(|| {
                self.rows.iter().position(|row| {
                    matches!(
                        row,
                        Row::Text {
                            role: Role::Selected,
                            ..
                        }
                    )
                })
            })
    }

    fn compose_layout(
        &self,
        size: Size,
        pad_y: u16,
        omit_gaps: bool,
        omit_title: bool,
        row_start: usize,
    ) -> Layout {
        let inner = Rect {
            x: padding_x(size.cols),
            y: pad_y,
            width: body_width(size.cols),
            height: size.rows.saturating_sub(2 * pad_y),
        };
        let mut complete = inner.width > 0 && inner.height > 0 && row_start == 0;
        let title_rows = if omit_title {
            if !self.title.is_empty() {
                complete = false;
            }
            0
        } else {
            wrapped_count(&self.title, inner.width)
        };
        let choices_width = self.choices.map_or(0, choice_width);
        let choices_fit = self.choices.is_some() && inner.height >= 2 && size.cols >= choices_width;
        if self.choices.is_some() && !choices_fit {
            complete = false;
        }
        let choice_row = u16::from(choices_fit);
        let before_choices = inner.height.saturating_sub(choice_row);
        let title_height = title_rows.min(before_choices);
        if title_height < title_rows {
            complete = false;
        }
        let mut status_rows = self
            .status
            .as_ref()
            .map_or(0, |status| wrapped_count(&status.text, inner.width));
        for notice in &self.notices {
            status_rows = status_rows.saturating_add(wrapped_count(&notice.text, inner.width));
        }
        let status_height = status_rows.min(before_choices.saturating_sub(title_height));
        if status_height < status_rows {
            complete = false;
        }
        let title = Rect {
            x: inner.x,
            y: inner.y,
            width: inner.width,
            height: title_height,
        };
        let status_y = inner
            .y
            .saturating_add(before_choices)
            .saturating_sub(status_height);
        let status = Rect {
            x: inner.x,
            y: status_y,
            width: inner.width,
            height: status_height,
        };
        let body_y = inner.y.saturating_add(title_height);
        let body = Rect {
            x: inner.x,
            y: body_y,
            width: inner.width,
            height: status_y.saturating_sub(body_y),
        };
        let body_bottom = body.y.saturating_add(body.height);

        let mut y = body.y;
        let mut suggestions = Rect::default();
        let mut priority_visible = false;
        for (index, row) in self.rows.iter().enumerate() {
            if index < row_start {
                continue;
            }
            match row {
                Row::Field {
                    label,
                    focused,
                    enabled,
                    ..
                } => {
                    let label_rows = wrapped_count(label, inner.width);
                    let available = body_bottom.saturating_sub(y);
                    if label_rows > available {
                        complete = false;
                        y = body_bottom;
                        continue;
                    }
                    y = y.saturating_add(label_rows);
                    if y < body_bottom {
                        y += 1;
                        if *focused && *enabled {
                            priority_visible = true;
                        }
                    } else {
                        complete = false;
                    }
                }
                Row::Text { text, role } => {
                    let height = wrapped_count(text, inner.width);
                    let available = body_bottom.saturating_sub(y);
                    if height > available {
                        complete = false;
                    }
                    if *role == Role::Selected && height > 0 && available > 0 {
                        priority_visible = true;
                    }
                    y = y.saturating_add(height).min(body_bottom);
                }
                Row::Gap => {
                    if omit_gaps {
                        continue;
                    }
                    if y < body_bottom {
                        y += 1;
                    } else {
                        complete = false;
                    }
                }
                Row::Suggestions { rows, .. } => {
                    let height = (*rows).min(body_bottom.saturating_sub(y));
                    if height < *rows {
                        complete = false;
                    }
                    if height > 0 && suggestions.height == 0 {
                        suggestions = Rect {
                            x: inner.x,
                            y,
                            width: inner.width,
                            height,
                        };
                    }
                    y = y.saturating_add(height);
                }
            }
        }

        let choice_body = choices_fit.then(|| {
            let button_y = inner.y + before_choices;
            Rect {
                x: 0,
                y: 0,
                width: size.cols,
                height: button_y.saturating_add(1),
            }
        });
        Layout {
            size,
            inner,
            title,
            body,
            status,
            suggestions,
            choice_body,
            complete,
            omit_gaps,
            omit_title,
            row_start,
            priority_visible,
        }
    }

    /// Compute content-local geometry for a concrete content-area size.
    ///
    /// Decorative vertical margins and gap rows collapse when needed to keep a
    /// focused editable field visible. `complete` remains false whenever any
    /// requested row is omitted or clipped.
    pub fn layout(&self, size: Size) -> Layout {
        let normal = self.compose_layout(size, padding_y(size.rows), false, false, 0);
        if normal.complete {
            return normal;
        }
        let compact = self.compose_layout(size, 0, true, false, 0);
        if compact.complete {
            return compact;
        }
        if let Some(index) = self.priority_row() {
            if compact.priority_visible {
                return compact;
            }
            let focused = self.compose_layout(size, 0, true, false, index);
            if focused.priority_visible {
                return focused;
            }
            let focused_without_title = self.compose_layout(size, 0, true, true, index);
            if focused_without_title.priority_visible {
                return focused_without_title;
            }
        }
        if compact.body.height > normal.body.height
            || (compact.choice_body.is_some() && normal.choice_body.is_none())
        {
            compact
        } else {
            normal
        }
    }

    /// Paint content, cursor, semantic roles and external faces into `surface`.
    ///
    /// The dialog replaces its surface's graphical placements. `place` may return
    /// false when a material or graphics capability is unavailable, in which case
    /// fields and actions keep their plain bracketed/text fallback.
    pub fn paint(
        &self,
        surface: &mut UiSurface,
        theme: &Theme,
        layout: &Layout,
        mut choices: Option<(&mut ChoiceRow, [bool; 2])>,
        place: &mut dyn FnMut(&mut Frame, Rect, Face) -> bool,
    ) {
        let size = layout.size;
        if surface.frame.size != size {
            surface.paint(size, Vec::new(), None);
        }
        if let Some((choices_row, _)) = choices.as_mut() {
            choices_row.clear_painted(&mut surface.frame);
        }
        surface.frame.images.clear();
        surface.frame.placements.clear();

        let mut lines: Vec<TextLine> = Vec::new();
        let mut spans: Vec<RoleSpan> = Vec::new();

        for (index, text) in wrap_cells(&self.title, layout.inner.width)
            .take(usize::from(layout.title.height))
            .enumerate()
        {
            add_line(
                &mut lines,
                &mut spans,
                Rect {
                    y: layout.title.y + index as u16,
                    height: 1,
                    ..layout.title
                },
                text,
                self.title_role,
            );
        }

        let body_bottom = layout.body.y + layout.body.height;
        let mut y = layout.body.y;
        let mut cursor = None;
        for row in self.rows.iter().skip(layout.row_start) {
            if y >= body_bottom {
                break;
            }
            match row {
                Row::Field {
                    label,
                    input,
                    focused,
                    enabled,
                } => {
                    let label_role = if *focused && *enabled {
                        Role::Accent
                    } else {
                        Role::Muted
                    };
                    for text in wrap_cells(label, layout.inner.width) {
                        if y >= body_bottom {
                            break;
                        }
                        add_line(
                            &mut lines,
                            &mut spans,
                            Rect {
                                x: layout.inner.x,
                                y,
                                width: layout.inner.width,
                                height: 1,
                            },
                            text,
                            label_role,
                        );
                        y += 1;
                    }
                    if y >= body_bottom {
                        break;
                    }
                    let rect = Rect {
                        x: layout.inner.x,
                        y,
                        width: layout.inner.width,
                        height: 1,
                    };
                    let graphical = place(
                        &mut surface.frame,
                        rect,
                        Face::Field {
                            focused: *focused && *enabled,
                        },
                    );
                    let (field, caret) = input_line(rect, input, graphical);
                    let role = if *enabled { Role::Base } else { Role::Muted };
                    lines.extend(field);
                    spans.push(RoleSpan { rect, role });
                    if *focused
                        && *enabled
                        && let Some(x) = caret
                    {
                        cursor = Some(Cursor {
                            x,
                            y,
                            visible: true,
                            blinking: true,
                            shape: CursorShape::Bar,
                            color: None,
                        });
                    }
                    y += 1;
                }
                Row::Text { text, role } => {
                    for text in wrap_cells(text, layout.inner.width) {
                        if y >= body_bottom {
                            break;
                        }
                        add_line(
                            &mut lines,
                            &mut spans,
                            Rect {
                                x: layout.inner.x,
                                y,
                                width: layout.inner.width,
                                height: 1,
                            },
                            text,
                            *role,
                        );
                        y += 1;
                    }
                }
                Row::Gap => {
                    if !layout.omit_gaps {
                        y += 1;
                    }
                }
                Row::Suggestions { rows, .. } => {
                    y = y.saturating_add((*rows).min(body_bottom.saturating_sub(y)));
                }
            }
        }

        let mut status_y = layout.status.y;
        let status_end = status_y.saturating_add(layout.status.height);
        for status in self.status.iter().chain(self.notices.iter()) {
            for text in wrap_cells(&status.text, layout.inner.width) {
                if status_y >= status_end {
                    break;
                }
                add_line(
                    &mut lines,
                    &mut spans,
                    Rect {
                        y: status_y,
                        height: 1,
                        ..layout.status
                    },
                    text,
                    status.role,
                );
                status_y += 1;
            }
        }
        surface.paint(size, lines, cursor);
        surface.apply_theme(theme, Role::Panel, &spans);

        if let Some((choices_row, enabled)) = choices {
            if let (Some(labels), Some(body)) = (self.choices, layout.choice_body) {
                choices_row.paint(
                    &mut surface.frame,
                    body,
                    labels,
                    theme.style(Role::Accent),
                    enabled,
                    |frame, rect, state, choice| place(frame, rect, Face::Choice { state, choice }),
                );
            } else {
                choices_row.clear_layout();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Theme;
    use bkpr_protocol::MouseEvent;

    fn size(cols: u16, rows: u16) -> Size {
        Size {
            cols,
            rows,
            cell_width: 9,
            cell_height: 18,
        }
    }

    fn row_text(surface: &UiSurface, y: u16) -> String {
        surface.frame.rows[usize::from(y)]
            .cells
            .iter()
            .map(|cell| cell.text.as_str())
            .collect()
    }

    #[test]
    fn content_fit_shrinks_short_dialogs_and_wraps_long_text_within_max() {
        let input = TextInput::new("renamed".into(), 128);
        let short = Dialog::new("Rename workspace")
            .gap()
            .field("Name", &input, true, true);
        let ideal = short.preferred_size(size(88, 30));
        assert!(ideal.cols < 40, "{ideal:?}");
        assert_eq!(ideal.rows, 6);

        let long_text = "a very long sentence that must wrap inside the available modal width";
        let input = TextInput::new(String::new(), 128);
        let wrapped = Dialog::new("Confirm")
            .gap()
            .field("Name", &input, true, true)
            .gap()
            .text(long_text, Role::Warning);
        let constrained = wrapped.preferred_size(size(24, 12));
        let layout = wrapped.layout(constrained);
        assert_eq!(layout.size().cols, 24);
        assert!(layout.complete());
        let mut surface = UiSurface::new(constrained);
        let mut no_face = |_: &mut Frame, _: Rect, _: Face| false;
        wrapped.paint(&mut surface, &Theme::default(), &layout, None, &mut no_face);
        let text: String = surface
            .frame
            .rows
            .iter()
            .map(|row| {
                row.cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Confirm"));
        assert!(text.contains("Name"));
        let compact: String = text.split_whitespace().collect();
        assert!(compact.contains("availablemodalwidth"));
    }

    #[test]
    fn fields_use_shared_faces_plain_fallback_and_focused_cursor() {
        let input = TextInput::new("src".into(), 128);
        let dialog = Dialog::new("Open")
            .gap()
            .field("Directory", &input, true, true);
        let area = dialog.preferred_size(size(60, 20));
        let layout = dialog.layout(area);
        let mut plain = UiSurface::new(area);
        let mut plain_place = |_: &mut Frame, _: Rect, _: Face| false;
        dialog.paint(
            &mut plain,
            &Theme::default(),
            &layout,
            None,
            &mut plain_place,
        );
        let painted: String = plain
            .frame
            .rows
            .iter()
            .flat_map(|row| row.cells.iter().map(|cell| cell.text.as_str()))
            .collect();
        assert!(painted.contains("[src"), "{painted}");
        assert!(plain.frame.cursor.visible);
        assert_eq!(plain.frame.cursor.y, layout.body().y + 2);

        let mut graphical = UiSurface::new(area);
        let mut faces = Vec::new();
        let mut place = |_: &mut Frame, rect: Rect, face: Face| {
            faces.push((rect, face));
            true
        };
        dialog.paint(&mut graphical, &Theme::default(), &layout, None, &mut place);
        assert!(
            faces
                .iter()
                .any(|(_, face)| matches!(face, Face::Field { focused: true }))
        );
        let painted: String = graphical
            .frame
            .rows
            .iter()
            .flat_map(|row| row.cells.iter().map(|cell| cell.text.as_str()))
            .collect();
        assert!(!painted.contains("[src"), "graphical face hides brackets");
        assert!(painted.contains(" src "));
    }

    #[test]
    fn choices_paint_through_choice_row_and_require_complete_content() {
        let input = TextInput::new("value".into(), 128);
        let labels = ChoiceLabels {
            cancel: "Cancel",
            affirm: "Apply",
        };
        let dialog = Dialog::new("Apply changes")
            .gap()
            .field("Name", &input, true, true)
            .gap()
            .choices(labels)
            .status("Waiting for confirmation", Role::Muted);
        let area = dialog.preferred_size(size(60, 20));
        let layout = dialog.layout(area);
        assert!(layout.complete());
        let mut surface = UiSurface::new(area);
        let mut row = ChoiceRow::unselected();
        let mut place = |_: &mut Frame, rect: Rect, face: Face| {
            if matches!(face, Face::Choice { .. }) {
                assert_eq!(rect.height, 1);
            }
            false
        };
        dialog.paint(
            &mut surface,
            &Theme::default(),
            &layout,
            Some((&mut row, [true, true])),
            &mut place,
        );
        let painted = row_text(&surface, layout.choices().unwrap().y);
        assert!(painted.contains("Cancel"), "{painted:?}");
        assert!(painted.contains("Apply"), "{painted:?}");

        let tiny = dialog.layout(size(60, 3));
        assert!(!tiny.complete());
    }

    #[test]
    fn suggestions_slot_tracks_layout_and_clips_to_remaining_body() {
        let dialog = Dialog::new("Paths")
            .gap()
            .suggestions(5, 40)
            .status("No matches", Role::Muted);
        let area = dialog.preferred_size(size(60, 20));
        let layout = dialog.layout(area);
        assert!(layout.complete());
        assert_eq!(layout.suggestions().unwrap().height, 5);
        assert_eq!(layout.suggestions().unwrap().x, 1);

        let small = dialog.layout(size(30, 6));
        assert!(!small.complete());
        assert_eq!(small.suggestions().unwrap().height, 4);
    }

    #[test]
    fn compact_layout_keeps_the_focused_input_and_caret_visible() {
        let primary = TextInput::new("workspace".into(), 128);
        let directory = TextInput::new("/tmp/al".into(), 128);
        let dialog = Dialog::new("Create workspace")
            .gap()
            .field("Name", &primary, false, true)
            .gap()
            .field("Working directory", &directory, true, true)
            .text("Blank directory keeps: /tmp/work", Role::Muted);
        for (rows, complete) in [(8, true), (5, false)] {
            let area = size(60, rows);
            let layout = dialog.layout(area);
            assert!(layout.compact());
            assert_eq!(layout.complete(), complete, "rows {rows}");
            let mut surface = UiSurface::new(area);
            let mut no_face = |_: &mut Frame, _: Rect, _: Face| false;
            dialog.paint(&mut surface, &Theme::default(), &layout, None, &mut no_face);
            let text: String = surface
                .frame
                .rows
                .iter()
                .map(|row| {
                    row.cells
                        .iter()
                        .map(|cell| cell.text.as_str())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("Working directory"), "{text}");
            assert!(text.contains("/tmp/al"), "{text}");
            assert!(surface.frame.cursor.visible, "rows {rows}");
            assert!(
                surface.frame.cursor.y >= layout.body().y
                    && surface.frame.cursor.y < layout.body().y + layout.body().height,
                "rows {rows}: cursor outside visible body"
            );
        }
    }

    #[test]
    fn shrinking_choices_retires_previous_hitboxes() {
        let labels = ChoiceLabels {
            cancel: "Cancel",
            affirm: "Confirm",
        };
        let dialog = Dialog::new("Confirm").gap().choices(labels);
        let mut row = ChoiceRow::unselected();
        let mut no_face = |_: &mut Frame, _: Rect, _: Face| false;
        let area = size(40, 12);
        let layout = dialog.layout(area);
        let mut surface = UiSurface::new(area);
        dialog.paint(
            &mut surface,
            &Theme::default(),
            &layout,
            Some((&mut row, [true, true])),
            &mut no_face,
        );
        let choice_y = layout.choices().unwrap().y;
        let text = row_text(&surface, choice_y);
        let x = text.find("Confirm").unwrap() as u16 + 1;
        assert_eq!(
            row.pointer(
                Some((x, choice_y)),
                bkpr_protocol::MouseButton::Left,
                bkpr_protocol::MouseAction::Press,
                [true, true],
            ),
            None
        );
        assert_eq!(
            row.pointer(
                Some((x, choice_y)),
                bkpr_protocol::MouseButton::Left,
                bkpr_protocol::MouseAction::Release,
                [true, true],
            ),
            Some(Choice::Affirm)
        );

        let tiny = size(10, 4);
        let tiny_layout = dialog.layout(tiny);
        assert!(tiny_layout.choices().is_none());
        let mut tiny_surface = UiSurface::new(tiny);
        dialog.paint(
            &mut tiny_surface,
            &Theme::default(),
            &tiny_layout,
            Some((&mut row, [true, true])),
            &mut no_face,
        );
        assert_eq!(
            row.pointer(
                Some((x, choice_y)),
                bkpr_protocol::MouseButton::Left,
                bkpr_protocol::MouseAction::Press,
                [true, true],
            ),
            None
        );
        assert_eq!(
            row.pointer(
                Some((x, choice_y)),
                bkpr_protocol::MouseButton::Left,
                bkpr_protocol::MouseAction::Release,
                [true, true],
            ),
            None
        );
    }

    #[test]
    fn choice_pointer_uses_content_local_geometry_and_disabled_buttons_ignore_clicks() {
        let labels = ChoiceLabels {
            cancel: "Cancel",
            affirm: "Confirm",
        };
        let dialog = Dialog::new("Confirm").choices(labels);
        let area = dialog.preferred_size(size(40, 12));
        let layout = dialog.layout(area);
        let mut surface = UiSurface::new(area);
        let mut row = ChoiceRow::unselected();
        let mut no_face = |_: &mut Frame, _: Rect, _: Face| false;
        dialog.paint(
            &mut surface,
            &Theme::default(),
            &layout,
            Some((&mut row, [true, false])),
            &mut no_face,
        );
        let choice_y = layout.choices().unwrap().y;
        let text = row_text(&surface, choice_y);
        let x = text.find("Confirm").unwrap() as u16;
        let mouse = MouseEvent {
            x: f32::from(x + 1),
            y: f32::from(choice_y),
            button: bkpr_protocol::MouseButton::Left,
            action: bkpr_protocol::MouseAction::Press,
            modifiers: 0,
        };
        assert_eq!(
            row.pointer(
                Some((mouse.x as u16, mouse.y as u16)),
                bkpr_protocol::MouseButton::Left,
                bkpr_protocol::MouseAction::Press,
                [true, false],
            ),
            None
        );
        let cancel_x = text.find("Cancel").unwrap() as u16;
        assert_eq!(
            row.pointer(
                Some((cancel_x + 1, choice_y)),
                bkpr_protocol::MouseButton::Left,
                bkpr_protocol::MouseAction::Press,
                [true, false],
            ),
            None
        );
        assert_eq!(
            row.pointer(
                Some((cancel_x + 1, choice_y)),
                bkpr_protocol::MouseButton::Left,
                bkpr_protocol::MouseAction::Release,
                [true, false],
            ),
            Some(Choice::Cancel)
        );
    }

    #[test]
    fn focused_input_remains_visible_in_one_and_two_row_content_areas() {
        let input = TextInput::new("hello".into(), 64);
        let labels = ChoiceLabels {
            cancel: "Cancel",
            affirm: "Confirm",
        };
        let dialog = Dialog::new("Change directory")
            .gap()
            .field("", &input, true, true)
            .text("Enter uses this directory.", Role::Muted)
            .gap()
            .choices(labels);
        for rows in [1_u16, 2] {
            let area = size(30, rows);
            let layout = dialog.layout(area);
            assert!(!layout.complete());
            let mut surface = UiSurface::new(area);
            let mut row = ChoiceRow::unselected();
            let mut no_face = |_: &mut Frame, _: Rect, _: Face| false;
            dialog.paint(
                &mut surface,
                &Theme::default(),
                &layout,
                Some((&mut row, [true, true])),
                &mut no_face,
            );
            assert!(row_text(&surface, 0).contains("hello"), "rows={rows}");
        }
    }

    #[test]
    fn selected_long_text_scrolls_into_small_viewport() {
        let long = format!("▸ /very/long/{}", "segment/".repeat(20));
        let mut dialog = Dialog::new("Open a new shell here").gap();
        for index in 0..8 {
            dialog = dialog.text(format!("option {index}"), Role::Base);
        }
        let dialog = dialog.text(long.clone(), Role::Selected);
        let area = size(24, 5);
        let layout = dialog.layout(area);
        assert!(!layout.complete());
        assert!(layout.row_start > 0, "{:?}", layout.row_start);
        let mut surface = UiSurface::new(area);
        let mut no_face = |_: &mut Frame, _: Rect, _: Face| false;
        dialog.paint(&mut surface, &Theme::default(), &layout, None, &mut no_face);
        let painted: String = (0..area.rows)
            .map(|y| row_text(&surface, y))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(painted.contains("/very/long"), "{painted}");
    }

    #[test]
    fn clearing_painted_choices_erases_previous_button_glyphs() {
        let labels = ChoiceLabels {
            cancel: "Cancel",
            affirm: "Confirm",
        };
        let dialog = Dialog::new("Confirm").choices(labels);
        let area = dialog.preferred_size(size(40, 12));
        let layout = dialog.layout(area);
        let mut surface = UiSurface::new(area);
        let mut row = ChoiceRow::unselected();
        let mut no_face = |_: &mut Frame, _: Rect, _: Face| false;
        dialog.paint(
            &mut surface,
            &Theme::default(),
            &layout,
            Some((&mut row, [true, true])),
            &mut no_face,
        );
        let choice_y = layout.choices().unwrap().y;
        assert!(row_text(&surface, choice_y).contains("Confirm"));
        row.clear_painted(&mut surface.frame);
        let cleared = row_text(&surface, choice_y);
        assert!(cleared.trim().is_empty(), "{cleared:?}");
    }

    #[test]
    fn dialog_repaint_preserves_mouse_press_until_matching_release() {
        let labels = ChoiceLabels {
            cancel: "Cancel",
            affirm: "Confirm",
        };
        let dialog = Dialog::new("Confirm").choices(labels);
        let area = dialog.preferred_size(size(40, 12));
        let layout = dialog.layout(area);
        let mut surface = UiSurface::new(area);
        let mut row = ChoiceRow::unselected();
        let mut no_face = |_: &mut Frame, _: Rect, _: Face| false;
        dialog.paint(
            &mut surface,
            &Theme::default(),
            &layout,
            Some((&mut row, [true, true])),
            &mut no_face,
        );
        let choice_y = layout.choices().unwrap().y;
        let text = row_text(&surface, choice_y);
        let point = (text.find("Confirm").unwrap() as u16 + 1, choice_y);
        assert_eq!(
            row.pointer(
                Some(point),
                bkpr_protocol::MouseButton::Left,
                bkpr_protocol::MouseAction::Press,
                [true, true],
            ),
            None
        );
        dialog.paint(
            &mut surface,
            &Theme::default(),
            &layout,
            Some((&mut row, [true, true])),
            &mut no_face,
        );
        assert_eq!(
            row.pointer(
                Some(point),
                bkpr_protocol::MouseButton::Left,
                bkpr_protocol::MouseAction::Release,
                [true, true],
            ),
            Some(Choice::Affirm)
        );
    }
}
