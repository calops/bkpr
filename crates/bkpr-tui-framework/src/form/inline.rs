use std::ops::Range;

use bkpr_protocol::{Cursor, CursorShape, Frame, MouseAction, MouseButton, Style};
use unicode_segmentation::UnicodeSegmentation;

use crate::button::{Button, Choice, State};
use crate::checkbox::Checkbox;
use crate::dialog::Face;
use crate::{Rect, Role, TextInput, Theme, caption_prefix, text, text_width, window::wrap_cells};

/// An action in a row of shared buttons.
#[derive(Clone, Copy)]
pub struct Action<'a, Id> {
    /// Stable identity, unique within this form layout.
    pub id: Id,
    /// Sanitized, single-line button caption.
    pub label: &'a str,
    /// Semantic treatment of the button face.
    pub choice: Choice,
    /// Current selection for a choice button; `None` for an ordinary action with no mark.
    pub selected: Option<bool>,
    /// Whether the action can receive focus and activate.
    pub enabled: bool,
}

impl<'a, Id> Action<'a, Id> {
    fn button(&self) -> Button<'a> {
        match self.selected {
            Some(selected) => Button::selectable(self.label, selected),
            None => Button::new(self.label),
        }
    }
}

/// Semantic content of a scrollable form. The caller owns values and action policy.
pub enum Row<'a, Id> {
    /// Wrapped static text with semantic ink.
    Text(&'a str, Role),
    /// Record the current layout row as a scroll destination without adding a row.
    /// Only the first anchor is retained.
    Anchor,
    /// One blank row between groups.
    Gap,
    /// A radio or checkbox with a wrapped label and optional description.
    Choice {
        /// Stable identity, unique within the form.
        id: Id,
        /// Single-line plain label.
        label: &'a str,
        /// Optional plain description, wrapped underneath the label.
        detail: Option<&'a str>,
        /// Use a radio mark for exclusive rather than independent selection.
        radio: bool,
        /// Current selection state.
        selected: bool,
        /// Whether the choice can receive focus and activate.
        enabled: bool,
    },
    /// A soft-wrapped editor; explicit newlines and grapheme byte offsets are retained.
    Input {
        /// Stable identity, unique within the form.
        id: Id,
        /// Current editor, including caret and byte limit.
        input: &'a TextInput,
        /// Minimum visible lines before transcript clipping, at least one.
        min_rows: u16,
        /// Whether the field can receive focus and edits.
        enabled: bool,
    },
    /// Right-aligned shared buttons, stacking when the full captions do not fit together.
    Actions(&'a [Action<'a, Id>]),
}

/// The visible slice of a form in the destination frame's cell coordinates.
#[derive(Clone, Copy)]
pub struct Viewport {
    /// Destination rectangle; width must equal the layout width.
    pub area: Rect,
    /// Form-local row mapped to the top of `area`.
    pub first_row: usize,
}

impl Viewport {
    fn project(self, x: u16, width: u16, rows: Range<usize>) -> Option<Rect> {
        let first = rows.start.max(self.first_row);
        let last = rows
            .end
            .min(self.first_row.saturating_add(usize::from(self.area.height)));
        (last > first && width > 0).then(|| Rect {
            x: self.area.x + x,
            y: self.area.y + (first - self.first_row) as u16,
            width,
            height: (last - first) as u16,
        })
    }
}

/// Keyboard activation keys, independent of the application's binding layer.
#[derive(Clone, Copy)]
pub enum Key {
    /// Activates a focused checkbox or radio choice.
    Space,
    /// Activates a focused button.
    Enter,
}

/// Pointer result to apply to the caller's current form and draft.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pointer<Id> {
    /// Focus a control; text fields also return the clicked UTF-8 byte offset.
    Focus(Id, Option<usize>),
    /// A matching release on the same visible, enabled control.
    Activate(Id),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Hit<Id> {
    id: Id,
    rect: Rect,
}

/// Focus and the current pointer gesture for one instance of an inline form.
pub struct Interaction<Id> {
    /// Identity of the focused control, if this form owns keyboard focus.
    pub focused: Option<Id>,
    point: Option<(u16, u16)>,
    pressed: Option<Hit<Id>>,
}

impl<Id> Default for Interaction<Id> {
    fn default() -> Self {
        Self {
            focused: None,
            point: None,
            pressed: None,
        }
    }
}

impl<Id: Copy + Eq> Interaction<Id> {
    /// Retire the gesture on scroll, resize or owner change, without clearing focus.
    pub fn cancel_pointer(&mut self) {
        self.point = None;
        self.pressed = None;
    }

    /// Route an event against the last submitted viewport. An absent point is outside
    /// the form; pass releases through even then to retire the capture.
    pub fn pointer(
        &mut self,
        layout: &Inline<'_, Id>,
        viewport: Viewport,
        point: Option<(u16, u16)>,
        button: MouseButton,
        action: MouseAction,
    ) -> Option<Pointer<Id>> {
        self.point = point;
        let hit = point.and_then(|(x, y)| layout.hit(viewport, x, y));
        match (button, action) {
            (MouseButton::Left, MouseAction::Press) => {
                self.pressed = None;
                let (control, hit) = hit?;
                self.focused = Some(hit.id);
                let byte = if let ControlKind::Input { input, lines } = &control.kind {
                    let (x, y) = point?;
                    let row = viewport.first_row + usize::from(y - viewport.area.y);
                    Some(lines.byte(
                        row - control.rows.start,
                        x.saturating_sub(hit.rect.x + lines.inset),
                        input,
                    ))
                } else {
                    self.pressed = Some(hit);
                    None
                };
                Some(Pointer::Focus(hit.id, byte))
            }
            (MouseButton::Left, MouseAction::Release) => {
                let pressed = self.pressed.take()?;
                let (_, hit) = hit?;
                (pressed == hit).then_some(Pointer::Activate(hit.id))
            }
            _ => None,
        }
    }
}

struct Prose {
    row: usize,
    x: u16,
    text: String,
    role: Role,
}

struct Control<'a, Id> {
    id: Id,
    enabled: bool,
    rows: Range<usize>,
    x: u16,
    width: u16,
    kind: ControlKind<'a>,
}

enum ControlKind<'a> {
    Choice(Checkbox<'a>),
    Input {
        input: &'a TextInput,
        lines: EditLines,
    },
    Button {
        button: Button<'a>,
        choice: Choice,
    },
}

/// Cell-width layout of an inline form, shared by transcript measurement, paint,
/// hit testing and focus navigation. Layout borrows its content and editor values.
pub struct Inline<'a, Id> {
    width: u16,
    height: usize,
    rim: bool,
    anchor: Option<usize>,
    prose: Vec<Prose>,
    controls: Vec<Control<'a, Id>>,
}

impl<'a, Id: Copy + Eq> Inline<'a, Id> {
    /// Arrange content at a fixed width. The height is not limited by the viewport.
    pub fn layout(width: u16, rows: impl IntoIterator<Item = Row<'a, Id>>) -> Self
    where
        Id: 'a,
    {
        let rim = width >= 8;
        let mut layout = Self {
            width,
            height: usize::from(rim),
            rim,
            anchor: None,
            prose: Vec::new(),
            controls: Vec::new(),
        };
        if width == 0 {
            return layout;
        }
        let x = u16::from(rim);
        let width = width - 2 * x;
        for row in rows {
            let start = layout.height;
            match row {
                Row::Text(value, role) => layout.wrap(value, x, width, role),
                Row::Anchor => {
                    layout.anchor.get_or_insert(start);
                }
                Row::Gap => layout.height += 1,
                Row::Choice {
                    id,
                    label,
                    detail,
                    radio,
                    selected,
                    enabled,
                } => {
                    let mark = choice_mark(Rect {
                        x,
                        y: 0,
                        width,
                        height: 1,
                    });
                    let indent = if width <= 2 {
                        0
                    } else {
                        (mark.width + 1).min(width - 1)
                    };
                    if width <= 2 {
                        layout.height += 1;
                    }
                    let role = if enabled { Role::Base } else { Role::Muted };
                    layout.wrap(label, x + indent, width - indent, role);
                    layout.height = layout.height.max(start + 1);
                    if let Some(detail) = detail {
                        layout.wrap(detail, x + indent, width - indent, Role::Muted);
                    }
                    let mark = if radio {
                        Checkbox::radio(selected, "")
                    } else {
                        Checkbox::new(selected, "")
                    };
                    layout.controls.push(Control {
                        id,
                        enabled,
                        rows: start..layout.height,
                        x,
                        width,
                        kind: ControlKind::Choice(mark),
                    });
                }
                Row::Input {
                    id,
                    input,
                    min_rows,
                    enabled,
                } => {
                    let lines = EditLines::new(&input.value, width, min_rows);
                    layout.height += lines.rows.len();
                    layout.controls.push(Control {
                        id,
                        enabled,
                        rows: start..layout.height,
                        x,
                        width,
                        kind: ControlKind::Input { input, lines },
                    });
                }
                Row::Actions(actions) if !actions.is_empty() => {
                    let preferred = actions
                        .iter()
                        .fold(0u16, |sum, action| {
                            sum.saturating_add(action.button().width())
                                .saturating_add(1)
                        })
                        .saturating_sub(1);
                    let stacked = preferred > width;
                    let mut right = x + width - preferred.min(width);
                    for action in actions {
                        let button = action.button();
                        let use_width = button.width().min(width);
                        layout.controls.push(Control {
                            id: action.id,
                            enabled: action.enabled,
                            rows: layout.height..layout.height + 1,
                            x: if stacked {
                                x + width - use_width
                            } else {
                                right
                            },
                            width: use_width,
                            kind: ControlKind::Button {
                                button,
                                choice: action.choice,
                            },
                        });
                        if stacked {
                            layout.height += 1;
                        } else {
                            right = right.saturating_add(use_width).saturating_add(1);
                        }
                    }
                    layout.height += usize::from(!stacked);
                }
                Row::Actions(_) => {}
            }
        }
        layout.height += usize::from(rim);
        layout
    }

    fn wrap(&mut self, value: &str, x: u16, width: u16, role: Role) {
        for text in wrap_cells(value, width) {
            self.prose.push(Prose {
                row: self.height,
                x,
                text,
                role,
            });
            self.height += 1;
        }
    }

    /// Unclipped row count, including the surrounding outline when it fits.
    pub fn height(&self) -> usize {
        self.height
    }

    /// Form-local row of the first declared anchor, including any upper outline.
    pub fn anchor_row(&self) -> Option<usize> {
        self.anchor
    }

    /// Move to the next or previous enabled control in reading order, wrapping.
    pub fn step(&self, current: Option<Id>, backwards: bool) -> Option<Id> {
        let at = current.and_then(|id| self.controls.iter().position(|control| control.id == id));
        let at = at.map_or(if backwards { self.controls.len() } else { 0 }, |i| {
            i + usize::from(!backwards)
        });
        let (before, after) = self.controls.split_at(at);
        if backwards {
            before
                .iter()
                .rev()
                .chain(after.iter().rev())
                .find(|c| c.enabled)
        } else {
            after.iter().chain(before).find(|c| c.enabled)
        }
        .map(|c| c.id)
    }

    /// Visible-interest row for an enabled control, using the current caret for a field.
    pub fn focus_row(&self, id: Id) -> Option<usize> {
        let control = self
            .controls
            .iter()
            .find(|control| control.id == id && control.enabled)?;
        let local = match &control.kind {
            ControlKind::Input { input, lines } => lines.caret(input).0,
            _ => 0,
        };
        Some(control.rows.start + local)
    }

    /// Target byte offset one visual row above or below a field's caret. Returns
    /// `None` at either end so the caller can move focus to another control instead.
    pub fn vertical(&self, id: Id, backwards: bool) -> Option<usize> {
        let control = self
            .controls
            .iter()
            .find(|control| control.id == id && control.enabled)?;
        let ControlKind::Input { input, lines } = &control.kind else {
            return None;
        };
        let (current, column) = lines.caret(input);
        let row = if backwards {
            current.checked_sub(1)?
        } else {
            current + 1
        };
        (row < lines.content_rows).then(|| lines.byte(row, column, input))
    }

    /// Return the enabled action for the focused control and key, if they match.
    pub fn activation(&self, id: Id, key: Key) -> Option<Id> {
        let kind = &self.controls.iter().find(|c| c.enabled && c.id == id)?.kind;
        matches!(
            (key, kind),
            (Key::Space, ControlKind::Choice(_)) | (Key::Enter, ControlKind::Button { .. })
        )
        .then_some(id)
    }

    fn hit(&self, viewport: Viewport, x: u16, y: u16) -> Option<(&Control<'a, Id>, Hit<Id>)> {
        if viewport.area.width != self.width || !viewport.area.contains(x, y) {
            return None;
        }
        self.controls.iter().filter(|c| c.enabled).find_map(|c| {
            let rect = viewport.project(c.x, c.width, c.rows.clone())?;
            rect.contains(x, y).then_some((c, Hit { id: c.id, rect }))
        })
    }

    /// Paint only the visible rows and return the visible edit cursor, if any.
    /// The caller supplies the transcript's prepared background cells. `place` is the
    /// attached render context's shared face provider; false requests the cell fallback
    /// without changing the layout or pointer coordinates.
    pub fn paint(
        &self,
        frame: &mut Frame,
        viewport: Viewport,
        theme: &Theme,
        interaction: &Interaction<Id>,
        mut place: impl FnMut(Rect, State, Face) -> bool,
    ) -> Option<Cursor> {
        let area = viewport.area;
        if area.width == 0
            || area.width != self.width
            || area.width > frame.size.cols.saturating_sub(area.x)
            || area.height > frame.size.rows.saturating_sub(area.y)
        {
            return None;
        }
        let project = |x, width, row| viewport.project(x, width, row..row + 1);
        if self.rim {
            let ink = theme.style(Role::Border);
            let end = viewport
                .first_row
                .saturating_add(usize::from(area.height))
                .min(self.height);
            for row in viewport.first_row..end {
                let rect = project(0, area.width, row).expect("visible form row");
                if row == 0 || row + 1 == self.height {
                    let (l, r) = if row == 0 {
                        ('╭', '╮')
                    } else {
                        ('╰', '╯')
                    };
                    let face: String = std::iter::once(l)
                        .chain(std::iter::repeat_n('─', usize::from(rect.width - 2)))
                        .chain(std::iter::once(r))
                        .collect();
                    paint_line(frame, rect, &face, ink);
                } else {
                    paint_line(frame, Rect { width: 1, ..rect }, "│", ink);
                    paint_line(
                        frame,
                        Rect {
                            x: rect.x + rect.width - 1,
                            width: 1,
                            ..rect
                        },
                        "│",
                        ink,
                    );
                }
            }
        }
        let start = self
            .prose
            .partition_point(|line| line.row < viewport.first_row);
        for line in &self.prose[start..] {
            let Some(rect) = project(line.x, self.width - line.x - u16::from(self.rim), line.row)
            else {
                break;
            };
            paint_line(frame, rect, &line.text, theme.style(line.role));
        }
        let mut cursor = None;
        let first = self
            .controls
            .partition_point(|control| control.rows.end <= viewport.first_row);
        for control in &self.controls[first..] {
            let Some(rect) = viewport.project(control.x, control.width, control.rows.clone())
            else {
                break;
            };
            let focused = control.enabled && interaction.focused == Some(control.id);
            let armed = interaction.pressed
                == Some(Hit {
                    id: control.id,
                    rect,
                });
            let pointer = State::at(rect, interaction.point, armed);
            let state = if !control.enabled {
                State::Disabled
            } else if focused && pointer == State::Idle {
                State::Hover
            } else {
                pointer
            };
            let role = match state {
                State::Disabled => Role::Muted,
                _ if focused => Role::Accent,
                State::Pressed | State::Hover => Role::Hover,
                State::Idle => Role::Base,
            };
            let mut ink = theme.style(role).clone();
            if focused {
                ink.underline = 1;
            }
            match &control.kind {
                ControlKind::Choice(choice) => {
                    if let Some(rect) = project(control.x, control.width, control.rows.start) {
                        let mark = choice_mark(rect);
                        let graphical =
                            mark.width >= 3 && place(mark, state, Face::Field { focused });
                        paint_line(frame, mark, &choice.line_with_face(mark, graphical).1, &ink);
                    }
                    if focused || state == State::Pressed {
                        // Retain a visible focus/press cue even when the mark has scrolled out.
                        for y in rect.y..rect.y + rect.height {
                            for cell in &mut frame.rows[usize::from(y)].cells
                                [usize::from(rect.x)..usize::from(rect.x + rect.width)]
                            {
                                cell.style.underline = 1;
                            }
                        }
                    }
                }
                ControlKind::Input { input, lines } => {
                    let graphical = lines.inset != 0
                        && usize::from(rect.height) == control.rows.len()
                        && place(rect, state, Face::Field { focused });
                    let (caret_y, caret_x) = lines.caret(input);
                    let start = control.rows.start.max(viewport.first_row) - control.rows.start;
                    for (index, line) in lines
                        .rows
                        .iter()
                        .enumerate()
                        .skip(start)
                        .take(usize::from(rect.height))
                    {
                        let y = rect.y + (index - start) as u16;
                        let line_rect = Rect {
                            y,
                            height: 1,
                            ..rect
                        };
                        let value = if line.replacement {
                            "�"
                        } else {
                            &input.value[line.start..line.end]
                        };
                        paint_line(frame, line_rect.inset_horizontal(lines.inset), value, &ink);
                        if lines.inset != 0 && !graphical {
                            let (l, r) = match (index == 0, index + 1 == lines.rows.len()) {
                                (true, true) => ("[", "]"),
                                (true, false) => ("╭", "╮"),
                                (false, true) => ("╰", "╯"),
                                (false, false) => ("│", "│"),
                            };
                            paint_line(
                                frame,
                                Rect {
                                    width: 1,
                                    ..line_rect
                                },
                                l,
                                &ink,
                            );
                            paint_line(
                                frame,
                                Rect {
                                    x: rect.x + rect.width - 1,
                                    width: 1,
                                    ..line_rect
                                },
                                r,
                                &ink,
                            );
                        }
                        if focused && index == caret_y {
                            cursor = Some(Cursor {
                                x: rect.x + lines.inset + caret_x,
                                y,
                                visible: true,
                                blinking: true,
                                shape: CursorShape::Bar,
                                color: None,
                            });
                        }
                    }
                }
                ControlKind::Button { button, choice } => {
                    let graphical = place(
                        rect,
                        state,
                        Face::Choice {
                            state,
                            choice: *choice,
                        },
                    );
                    let button_role = if !control.enabled {
                        Role::Muted
                    } else if *choice == Choice::Affirm {
                        Role::Accent
                    } else {
                        Role::Base
                    };
                    ink = theme.style(button_role).clone();
                    if focused {
                        ink.underline = 1;
                    }
                    if *choice == Choice::Cancel {
                        button.paint_with_ink(frame, rect, &ink, state, graphical);
                    } else {
                        button.paint(frame, rect, &ink, state, graphical);
                    }
                }
            }
        }
        cursor
    }
}

fn choice_mark(rect: Rect) -> Rect {
    Checkbox::mark(if rect.width <= 4 {
        Rect { width: 1, ..rect }
    } else {
        rect
    })
}

fn paint_line(frame: &mut Frame, rect: Rect, value: &str, ink: &Style) {
    let style = &frame.rows[usize::from(rect.y)].cells[usize::from(rect.x)].style;
    let (background, background_source) = (style.background, style.background_source);
    text(
        frame,
        rect.x,
        rect.y,
        caption_prefix(value, rect.width).0,
        false,
    );
    for cell in &mut frame.rows[usize::from(rect.y)].cells
        [usize::from(rect.x)..usize::from(rect.x + rect.width)]
    {
        cell.style.clone_from(ink);
        cell.style.background = background;
        cell.style.background_source = background_source;
    }
}

struct EditLine {
    start: usize,
    end: usize,
    replacement: bool,
}

struct EditLines {
    rows: Vec<EditLine>,
    content_rows: usize,
    inset: u16,
    width: u16,
}

impl EditLines {
    fn new(value: &str, width: u16, min_rows: u16) -> Self {
        let inset = u16::from(width >= 4);
        let width = width - 2 * inset;
        let mut rows = Vec::new();
        let mut start = 0;
        let mut used = 0;
        let mut replacement = false;
        for (byte, glyph) in value.grapheme_indices(true) {
            let cells = text_width(glyph);
            if glyph == "\n" || (byte > start && (used + cells > usize::from(width) || replacement))
            {
                rows.push(EditLine {
                    start,
                    end: byte,
                    replacement,
                });
                start = byte;
                used = 0;
                replacement = false;
            }
            if glyph == "\n" {
                start += 1;
            } else if cells > usize::from(width) {
                replacement = true;
            } else {
                used += cells;
            }
        }
        rows.push(EditLine {
            start,
            end: value.len(),
            replacement,
        });
        let content_rows = rows.len();
        rows.resize_with(rows.len().max(usize::from(min_rows)), || EditLine {
            start: value.len(),
            end: value.len(),
            replacement: false,
        });
        Self {
            rows,
            content_rows,
            inset,
            width,
        }
    }

    fn caret(&self, input: &TextInput) -> (usize, u16) {
        let index =
            self.rows[..self.content_rows].partition_point(|row| row.start <= input.cursor) - 1;
        let row = &self.rows[index];
        let byte = input.cursor.min(row.end);
        let cells = if row.replacement {
            usize::from(byte > row.start)
        } else {
            text_width(&input.value[row.start..byte])
        };
        (index, cells.min(usize::from(self.width - 1)) as u16)
    }

    fn byte(&self, row: usize, column: u16, input: &TextInput) -> usize {
        let row = &self.rows[row];
        if row.replacement {
            return if column == 0 { row.start } else { row.end };
        }
        let mut used = 0;
        for (byte, glyph) in input.value[row.start..row.end].grapheme_indices(true) {
            used += text_width(glyph);
            if used > usize::from(column) {
                return row.start + byte;
            }
        }
        row.end
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::Size;

    fn frame() -> Frame {
        crate::blank(Size {
            cols: 40,
            rows: 20,
            cell_width: 8,
            cell_height: 16,
        })
    }

    fn view(width: u16, height: u16, first_row: usize) -> Viewport {
        Viewport {
            area: Rect {
                x: 2,
                y: 1,
                width,
                height,
            },
            first_row,
        }
    }

    #[test]
    fn clipped_wrapped_choice_has_the_same_full_row_hits_in_both_skins() {
        let layout = Inline::layout(
            12,
            [
                Row::Choice {
                    id: 1,
                    label: "Above the composer",
                    detail: Some("Kept beside drafts"),
                    radio: true,
                    selected: true,
                    enabled: true,
                },
                Row::Choice {
                    id: 2,
                    label: "Below",
                    detail: None,
                    radio: false,
                    selected: false,
                    enabled: true,
                },
            ],
        );
        let theme = Theme::default();
        for graphical in [false, true] {
            let mut frame = frame();
            let mut interaction = Interaction::default();
            let whole = view(12, layout.height() as u16, 0);
            layout.paint(&mut frame, whole, &theme, &interaction, |_, _, _| graphical);
            assert_eq!(
                frame.rows[2].cells[3].text,
                if graphical { " " } else { "(" }
            );
            assert_eq!(frame.rows[2].cells[4].text, "●");

            let clipped = view(12, 1, 2);
            let mut frame = crate::blank(frame.size);
            layout.paint(&mut frame, clipped, &theme, &interaction, |_, _, _| {
                graphical
            });
            assert_eq!(frame.rows[1].cells[7].text, "t");
            assert_eq!(frame.rows[2].cells[7].text, " ");
            let hit = Some((11, 1)); // edge of a visible continuation, past its text
            assert_eq!(
                interaction.pointer(&layout, clipped, hit, MouseButton::Left, MouseAction::Press),
                Some(Pointer::Focus(1, None))
            );
            assert_eq!(
                interaction.pointer(&layout, whole, hit, MouseButton::Left, MouseAction::Release),
                None
            );
            interaction.pointer(&layout, clipped, hit, MouseButton::Left, MouseAction::Press);
            assert_eq!(
                interaction.pointer(
                    &layout,
                    clipped,
                    hit,
                    MouseButton::Left,
                    MouseAction::Release
                ),
                Some(Pointer::Activate(1))
            );
        }
    }

    #[test]
    fn narrow_footer_stacks_without_giving_disabled_send_focus_or_capture() {
        let actions = [
            Action {
                id: 2,
                label: "Dismiss",
                choice: Choice::Cancel,
                selected: None,
                enabled: true,
            },
            Action {
                id: 3,
                label: "Send answer",
                choice: Choice::Affirm,
                selected: None,
                enabled: false,
            },
        ];
        let layout = Inline::layout(
            7,
            [
                Row::Choice {
                    id: 1,
                    label: "Other",
                    detail: None,
                    radio: false,
                    selected: false,
                    enabled: true,
                },
                Row::Actions(&actions),
            ],
        );
        assert_eq!(layout.step(None, false), Some(1));
        assert_eq!(layout.step(Some(1), false), Some(2));
        assert_eq!(layout.step(Some(2), false), Some(1));
        assert_eq!(layout.step(Some(1), true), Some(2));
        assert_eq!(layout.activation(1, Key::Enter), None);
        assert_eq!(layout.activation(1, Key::Space), Some(1));
        assert_eq!(layout.activation(2, Key::Enter), Some(2));
        assert_eq!(layout.activation(3, Key::Enter), None);
        let mut state = Interaction::default();
        let viewport = view(7, layout.height() as u16, 0);
        let row = viewport.area.y + layout.focus_row(2).unwrap() as u16;
        assert_eq!(
            state.pointer(
                &layout,
                viewport,
                Some((4, row + 1)),
                MouseButton::Left,
                MouseAction::Press
            ),
            None
        );
        assert_eq!(
            state.pointer(
                &layout,
                viewport,
                Some((4, row)),
                MouseButton::Left,
                MouseAction::Release
            ),
            None
        );
    }

    #[test]
    fn button_selection_is_visible_without_ink_or_hit_geometry_changes() {
        let theme = Theme::default();
        let preferred = Button::selectable("Yes", false).width();
        assert_eq!(Button::selectable("Yes", true).width(), preferred);
        for width in [1, 2, 3, 4, 5, 24] {
            let paint = |selected, graphical| {
                let actions = [Action {
                    id: 1,
                    label: "Yes",
                    choice: Choice::Cancel,
                    selected: Some(selected),
                    enabled: true,
                }];
                let layout = Inline::layout(width, [Row::Actions(&actions)]);
                let viewport = view(width, layout.height() as u16, 0);
                let mut frame = frame();
                let mut interaction = Interaction::default();
                let mut face = None;
                layout.paint(&mut frame, viewport, &theme, &interaction, |rect, _, _| {
                    face = Some(rect);
                    graphical
                });
                let rect = face.unwrap();
                if width >= preferred + 2 {
                    assert_eq!(rect.width, preferred);
                }
                for x in viewport.area.x..viewport.area.x + width {
                    let hit = Some((x, rect.y));
                    let inside = rect.contains(x, rect.y);
                    assert_eq!(
                        interaction.pointer(
                            &layout,
                            viewport,
                            hit,
                            MouseButton::Left,
                            MouseAction::Press
                        ),
                        inside.then_some(Pointer::Focus(1, None)),
                    );
                    assert_eq!(
                        interaction.pointer(
                            &layout,
                            viewport,
                            hit,
                            MouseButton::Left,
                            MouseAction::Release
                        ),
                        inside.then_some(Pointer::Activate(1)),
                    );
                }
                (frame, rect)
            };
            let (plain, plain_rect) = paint(false, false);
            for graphical in [false, true] {
                let (unselected, empty_rect) = paint(false, graphical);
                let (selected, full_rect) = paint(true, graphical);
                assert_eq!(empty_rect, plain_rect);
                assert_eq!(full_rect, plain_rect);

                let cells = |rect: Rect| usize::from(rect.x)..usize::from(rect.x + rect.width);
                let y = usize::from(full_rect.y);
                let plain_mark = plain.rows[y].cells[cells(plain_rect)]
                    .iter()
                    .position(|cell| cell.text == "○")
                    .unwrap();
                let line = |frame: &Frame| {
                    frame.rows[y].cells[cells(full_rect)]
                        .iter()
                        .map(|cell| cell.text.as_str())
                        .collect::<String>()
                };
                assert_eq!(
                    unselected.rows[y].cells[usize::from(full_rect.x) + plain_mark].text,
                    "○"
                );
                let empty = line(&unselected);
                assert_eq!(line(&selected), empty.replace('○', "●"));
                if width >= preferred + 2 {
                    assert!(empty.contains("○ Yes"));
                }
            }
        }
    }

    #[test]
    fn multiline_caret_navigation_and_pointer_use_grapheme_byte_offsets() {
        let mut input = TextInput::multiline(128);
        assert!(input.insert("hello界\nb👩‍💻d"));
        input.edit(crate::EditAction::Left);
        let layout = Inline::layout(
            8,
            [Row::Input {
                id: 1,
                input: &input,
                min_rows: 5,
                enabled: true,
            }],
        );
        let mut state = Interaction {
            focused: Some(1),
            ..Interaction::default()
        };
        assert_eq!(layout.focus_row(1), Some(3));
        assert_eq!(layout.vertical(1, true), Some("hello界".len()));
        assert_eq!(layout.vertical(1, false), None);
        let viewport = view(8, 1, 2);
        let mut frame = frame();
        let theme = Theme::default();
        assert!(
            layout
                .paint(&mut frame, viewport, &theme, &state, |_, _, _| panic!(
                    "a clipped field must not place its full face"
                ))
                .is_none()
        );
        let viewport = view(8, layout.height() as u16, 0);
        let plain = layout
            .paint(&mut frame, viewport, &theme, &state, |_, _, _| false)
            .unwrap();
        let graphical = layout
            .paint(&mut frame, viewport, &theme, &state, |_, _, _| true)
            .unwrap();
        assert_eq!((plain.x, plain.y), (7, 4));
        assert_eq!((plain.x, plain.y), (graphical.x, graphical.y));
        assert_eq!(
            state.pointer(
                &layout,
                viewport,
                Some((6, 4)),
                MouseButton::Left,
                MouseAction::Press
            ),
            Some(Pointer::Focus(1, Some("hello界\nb".len()))),
        );
        assert_eq!(input.value, "hello界\nb👩‍💻d");
    }

    #[test]
    fn editor_at_one_column_keeps_wide_input_and_never_overpaints_neighbours() {
        let mut input = TextInput::multiline(16);
        assert!(input.insert("界x"));
        let layout = Inline::layout(
            1,
            [Row::Input {
                id: 1,
                input: &input,
                min_rows: 1,
                enabled: true,
            }],
        );
        let mut frame = frame();
        text(&mut frame, 3, 1, "z", false);
        let state = Interaction {
            focused: Some(1),
            ..Interaction::default()
        };
        let cursor = layout
            .paint(
                &mut frame,
                view(1, 2, 0),
                &Theme::default(),
                &state,
                |_, _, _| false,
            )
            .unwrap();
        assert_eq!((cursor.x, cursor.y), (2, 2));
        assert_eq!(frame.rows[1].cells[2].text, "�");
        assert_eq!(frame.rows[1].cells[3].text, "z");
        assert_eq!(input.value, "界x");
    }
}
