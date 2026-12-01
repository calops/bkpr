//! Shared client-local path prompt. Callers own path use and any filesystem work.
use crate::{
    chrome_graphics::{ChromeGraphics, FormControlFace},
    keyguide::{self, Action as KeyAction, ChatAction, Context},
};
use bkpr_protocol::{Cursor, CursorShape, Frame, KeyEvent, MouseAction, MouseButton};
use bkpr_tui_framework::{
    Rect, Role, RoleSpan, TextInput, Theme, UiSurface,
    button::{Button, State},
    form::input_line,
};
use std::path::PathBuf;
use termwiz::input::MouseEvent;

const MAX_PATH_BYTES: usize = 4096;
const CONTROL_ERROR: &str = "Enter one literal path without control characters";

/// Outcome of an interaction with the local path prompt.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::app) enum Action {
    /// Keep editing.
    None,
    /// Dismiss the prompt without using the input.
    Close,
    /// Use the exact path the user confirmed, without expanding or resolving it.
    Submit(PathBuf),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Control {
    Confirm,
    Cancel,
}

const CONTROLS: [Control; 2] = [Control::Confirm, Control::Cancel];

/// Editable literal UTF-8 path with shared form faces and modal edit bindings.
pub(in crate::app) struct PathForm {
    title: &'static str,
    submit: &'static str,
    input: TextInput,
    control_error: bool,
    buttons: [Option<Rect>; CONTROLS.len()],
    pointer: Option<(u16, u16)>,
    pressed: Option<Control>,
}

impl PathForm {
    /// Preferred outer height, including the border, title, input, hint, and buttons.
    pub(in crate::app) const HEIGHT: u16 = 6;

    /// Open a prompt with a literal path suggestion; invalid text is rejected.
    pub(in crate::app) fn new(title: &'static str, submit: &'static str, value: String) -> Self {
        let control_error = value.chars().any(char::is_control);
        let value = if control_error { String::new() } else { value };
        Self {
            title,
            submit,
            input: TextInput::new(value, MAX_PATH_BYTES),
            control_error,
            buttons: [None; CONTROLS.len()],
            pointer: None,
            pressed: None,
        }
    }

    /// Insert text literally or reject the entire insertion if it contains controls.
    pub(in crate::app) fn paste(&mut self, text: &str) {
        if !text.is_empty() {
            self.cancel_press();
            self.control_error = text.chars().any(char::is_control);
            if !self.control_error {
                self.input.insert(text);
            }
        }
    }

    /// Retire the current pointer gesture on overlay or layout changes.
    pub(in crate::app) fn cancel_press(&mut self) {
        self.pressed = None;
        self.pointer = None;
    }

    /// Whether the displayed value can be confirmed without changing it.
    pub(in crate::app) fn can_submit(&self, writable: bool) -> bool {
        writable
            && !self.input.value.is_empty()
            && !self.control_error
            && self.input.error().is_none()
    }

    fn submit(&mut self, writable: bool) -> Action {
        if self.can_submit(writable) {
            self.input.cursor = 0;
            Action::Submit(PathBuf::from(std::mem::take(&mut self.input.value)))
        } else {
            Action::None
        }
    }

    /// Edit, dismiss, or explicitly confirm via the shared modal edit bindings.
    pub(in crate::app) fn key(&mut self, event: &KeyEvent, writable: bool) -> Action {
        if event.action == bkpr_protocol::KeyAction::Release {
            return Action::None;
        }
        match keyguide::lookup(Context::LocalPath, event) {
            Some(KeyAction::Cancel) => return Action::Close,
            Some(KeyAction::Chat(ChatAction::ConfirmPath)) => return self.submit(writable),
            Some(KeyAction::Edit(edit)) if writable => {
                self.cancel_press();
                if self.input.edit(edit) || edit == bkpr_tui_framework::EditAction::Clear {
                    self.control_error = false;
                }
            }
            None if writable && event.modifiers & 14 == 0 => self.paste(&event.text),
            _ => {}
        }
        Action::None
    }

    /// Activate the painted action only on release of the original matching press.
    pub(in crate::app) fn mouse(
        &mut self,
        mouse: MouseEvent,
        action: MouseAction,
        button: MouseButton,
        writable: bool,
    ) -> Action {
        self.pointer = Some((mouse.x, mouse.y));
        let hit = CONTROLS
            .into_iter()
            .zip(self.buttons)
            .find_map(|(control, rect)| {
                rect.filter(|rect| rect.contains(mouse.x, mouse.y))
                    .map(|_| control)
            });
        match (action, button) {
            (MouseAction::Press, MouseButton::Left) => {
                self.pressed =
                    hit.filter(|control| *control != Control::Confirm || self.can_submit(writable));
            }
            (MouseAction::Release, MouseButton::Left) => {
                if let Some(control) = self.pressed.take().filter(|control| Some(*control) == hit) {
                    return match control {
                        Control::Confirm => self.submit(writable),
                        Control::Cancel => Action::Close,
                    };
                }
            }
            _ => {}
        }
        Action::None
    }

    /// Paint the prompt into the existing modal text and below-text effects surfaces.
    pub(in crate::app) fn paint(
        &mut self,
        surface: &mut UiSurface,
        effects: &mut Frame,
        theme: &Theme,
        graphics: &ChromeGraphics,
        writable: bool,
    ) {
        let size = effects.size;
        let inset = u16::from(size.cols >= 5);
        let row = |y| Rect {
            x: inset,
            y,
            width: size.cols - inset * 2,
            height: 1,
        };
        let mut lines = Vec::with_capacity(5);
        let mut spans = Vec::with_capacity(5);
        let mut add = |line: (Rect, String, bool), role| {
            spans.push(RoleSpan { rect: line.0, role });
            lines.push(line);
        };
        let field_row = u16::from(size.rows >= 3);
        if field_row != 0 {
            add((row(0), self.title.into(), false), Role::Title);
        }
        let mut place = graphics.form_control_painter();
        let rect = row(field_row);
        let graphical = place(
            effects,
            rect,
            State::Idle,
            FormControlFace::Recessed { focused: writable },
        );
        let (field, caret) = input_line(rect, &self.input, graphical);
        for line in field {
            add(line, if writable { Role::Base } else { Role::Muted });
        }
        let hint = if self.control_error {
            Some(CONTROL_ERROR)
        } else {
            self.input.error()
        };
        if size.rows >= 4 {
            add(
                (
                    row(2),
                    hint.unwrap_or("Client-local path · no shell expansion")
                        .into(),
                    false,
                ),
                if hint.is_some() {
                    Role::Error
                } else {
                    Role::Muted
                },
            );
        }
        let cursor = caret.filter(|_| writable).map(|x| Cursor {
            x,
            y: field_row,
            visible: true,
            blinking: true,
            shape: CursorShape::Bar,
            color: None,
        });
        surface.paint(size, lines, cursor);
        surface.apply_theme(theme, Role::Panel, &spans);
        let confirm = Button::new(self.submit);
        let cancel = Button::new("Cancel");
        let mut bounds = [None; CONTROLS.len()];
        if size.rows >= 2 {
            let rect = row(size.rows - 1);
            let width = rect.width.min(confirm.width());
            bounds[0] = Some(Rect {
                x: rect.x + rect.width - width,
                width,
                ..rect
            });
            if rect.width > width + cancel.width() {
                bounds[1] = Some(Rect {
                    width: cancel.width(),
                    ..rect
                });
            }
        }
        if self.buttons != bounds {
            self.cancel_press();
            self.buttons = bounds;
        }
        for ((control, button), rect) in CONTROLS.into_iter().zip([confirm, cancel]).zip(bounds) {
            let Some(rect) = rect else { continue };
            let state = if control != Control::Confirm || self.can_submit(writable) {
                State::at(rect, self.pointer, self.pressed == Some(control))
            } else {
                State::Disabled
            };
            let face = if control == Control::Confirm {
                FormControlFace::Action
            } else {
                FormControlFace::Neutral
            };
            let graphical = place(effects, rect, state, face);
            button.paint(
                &mut surface.frame,
                rect,
                theme.style(Role::Accent),
                state,
                graphical,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bordered_attach_dialog_paints_and_accepts_its_confirm_button() {
        let path = "résumé final.txt";
        for rows in [16, 5] {
            let screen = bkpr_protocol::Size {
                cols: 44,
                rows,
                cell_width: 9,
                cell_height: 18,
            };
            let placement =
                bkpr_tui_framework::overlay::Placement::centered(screen, 38, PathForm::HEIGHT);
            let content = placement.content.size(screen);
            let mut surface = UiSurface::new(content);
            let mut form = PathForm::new("Attach local file", "Select file", path.into());
            form.paint(
                &mut surface,
                &mut bkpr_tui_framework::graphics_frame(content),
                &Theme::default(),
                &ChromeGraphics::new(None).unwrap(),
                true,
            );
            let row = surface.frame.rows.last().unwrap();
            let label: String = row.cells.iter().map(|cell| cell.text.as_str()).collect();
            let x = label.find("Select file").expect("visible confirm label") as u16;
            let mouse = MouseEvent {
                x,
                y: content.rows - 1,
                mouse_buttons: termwiz::input::MouseButtons::LEFT,
                modifiers: termwiz::input::Modifiers::empty(),
            };
            assert_eq!(
                form.mouse(mouse.clone(), MouseAction::Press, MouseButton::Left, true),
                Action::None
            );
            assert_eq!(
                form.mouse(mouse, MouseAction::Release, MouseButton::Left, true),
                Action::Submit(path.into())
            );
        }
    }

    #[test]
    fn confirm_preserves_spaces_unicode_and_shell_metacharacters() {
        let mut form = PathForm::new("Attach", "Select", String::new());
        let path = "  ~/néw/$HOME disk\\copy  ";
        form.paste(path);
        assert_eq!(form.submit(false), Action::None);
        assert_eq!(form.submit(true), Action::Submit(PathBuf::from(path)));
    }

    #[test]
    fn invalid_insertion_cannot_confirm_a_partial_or_previous_path() {
        let mut form = PathForm::new("Attach", "Select", "one".into());
        form.paste("\ntwo");
        assert_eq!(form.input.value, "one");
        assert_eq!(form.submit(true), Action::None);
        form.paste("-two");
        assert_eq!(form.submit(true), Action::Submit(PathBuf::from("one-two")));
    }
}
