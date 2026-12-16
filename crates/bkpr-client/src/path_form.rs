//! Shared client-local path prompt. Callers own path use and any filesystem work.
use crate::{
    chrome_graphics::{ChromeGraphics, FormControlFace},
    keyguide::{self, Action as KeyAction, ChatAction, Context},
};
use bkpr_protocol::{Frame, KeyEvent, MouseAction, MouseButton, Size};
use bkpr_tui_framework::dialog::{Dialog, Face};
use bkpr_tui_framework::{
    Rect, Role, TextInput, Theme, UiSurface,
    button::{Choice, ChoiceLabels, ChoiceRow, State},
};
use std::path::{Path, PathBuf};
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

/// Editable literal UTF-8 path with shared form faces and modal edit bindings.
pub(in crate::app) struct PathForm {
    title: &'static str,
    submit: &'static str,
    base: Option<String>,
    input: TextInput,
    rejection: Option<&'static str>,
    choices: ChoiceRow,
}

fn build_dialog<'a>(
    title: &'a str,
    submit: &'static str,
    base: Option<&'a str>,
    input: &'a TextInput,
    rejection: Option<&'a str>,
    writable: bool,
) -> Dialog<'a> {
    let error = rejection.or_else(|| input.error());
    let mut dialog = Dialog::new(title)
        .gap()
        .field("", input, writable, writable);
    if let Some(error) = error {
        dialog = dialog.text(error, Role::Error);
    }
    if let Some(base) = base {
        dialog = dialog.text(base, Role::Muted);
    } else if error.is_none() {
        dialog = dialog.text("Client-local path · no shell expansion", Role::Muted);
    }
    dialog.gap().choices(ChoiceLabels {
        cancel: "Cancel",
        affirm: submit,
    })
}

impl PathForm {
    /// Preferred content-area size including margins, input, hints and actions.
    pub(in crate::app) fn preferred_size(&self, max: Size) -> Size {
        build_dialog(
            self.title,
            self.submit,
            self.base.as_deref(),
            &self.input,
            self.rejection,
            true,
        )
        .preferred_size(max)
    }

    /// Display the client folder used for relative destinations without modifying the field.
    pub(in crate::app) fn with_base(mut self, path: &Path) -> Self {
        let display = super::display_label(path.as_os_str().as_encoded_bytes());
        self.base = Some(format!("Client Downloads: {display}"));
        self
    }

    /// Open a prompt with a literal path suggestion; invalid text is rejected.
    pub(in crate::app) fn new(title: &'static str, submit: &'static str, value: String) -> Self {
        let control_error = value.chars().any(char::is_control);
        let value = if control_error { String::new() } else { value };
        Self {
            title,
            submit,
            base: None,
            input: TextInput::new(value, MAX_PATH_BYTES),
            rejection: control_error.then_some(CONTROL_ERROR),
            choices: ChoiceRow::unselected(),
        }
    }

    /// Restore the rejected submission so the user can correct it without retyping it.
    pub(in crate::app) fn reject(&mut self, value: String, error: &'static str) {
        self.input = TextInput::new(value, MAX_PATH_BYTES);
        self.rejection = Some(error);
        self.cancel_press();
    }

    /// Insert text literally or reject the entire insertion if it contains controls.
    pub(in crate::app) fn paste(&mut self, text: &str) {
        if !text.is_empty() {
            self.cancel_press();
            self.rejection = text.chars().any(char::is_control).then_some(CONTROL_ERROR);
            if self.rejection.is_none() {
                self.input.insert(text);
            }
        }
    }

    /// Retire the current pointer gesture on overlay or layout changes.
    pub(in crate::app) fn cancel_press(&mut self) {
        self.choices.cancel_press();
    }

    /// Whether the displayed value can be confirmed without changing it.
    pub(in crate::app) fn can_submit(&self, writable: bool) -> bool {
        writable
            && !self.input.value.is_empty()
            && self.rejection.is_none()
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
                    self.rejection = None;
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
        let enabled = [true, self.can_submit(writable)];
        match self
            .choices
            .pointer(Some((mouse.x, mouse.y)), button, action, enabled)
        {
            Some(Choice::Affirm) => self.submit(writable),
            Some(Choice::Cancel) => Action::Close,
            None => Action::None,
        }
    }

    /// Paint the prompt through the shared content-fitted dialog component.
    pub(in crate::app) fn paint(
        &mut self,
        surface: &mut UiSurface,
        size: Size,
        theme: &Theme,
        graphics: &ChromeGraphics,
        writable: bool,
    ) {
        let Self {
            title,
            submit,
            base,
            input,
            rejection,
            choices,
        } = self;
        let can_submit =
            writable && !input.value.is_empty() && rejection.is_none() && input.error().is_none();
        let dialog = build_dialog(
            title,
            submit,
            base.as_deref(),
            &*input,
            *rejection,
            writable,
        );
        let layout = dialog.layout(size);
        let mut place_control = graphics.form_control_painter();
        let mut place = |frame: &mut Frame, rect: Rect, face: Face| match face {
            Face::Field { focused } => place_control(
                frame,
                rect,
                State::Idle,
                FormControlFace::Recessed { focused },
            ),
            Face::Choice { state, choice } => {
                place_control(frame, rect, state, FormControlFace::from(choice))
            }
        };
        let enabled = [true, can_submit];
        dialog.paint(
            surface,
            theme,
            &layout,
            Some((&mut *choices, enabled)),
            &mut place,
        );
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
            let mut form = PathForm::new("Attach local file", "Select file", path.into());
            let preferred = form.preferred_size(Size {
                cols: 36,
                rows: screen.rows.saturating_sub(2),
                ..screen
            });
            let placement = bkpr_tui_framework::overlay::Placement::centered(
                screen,
                38,
                preferred.rows.saturating_add(2),
            );
            let content = placement.content.size(screen);
            let mut surface = UiSurface::new(content);
            form.paint(
                &mut surface,
                content,
                &Theme::default(),
                &ChromeGraphics::new(None).unwrap(),
                true,
            );
            let (button_y, label) = surface
                .frame
                .rows
                .iter()
                .enumerate()
                .find_map(|(y, row)| {
                    let label: String = row.cells.iter().map(|cell| cell.text.as_str()).collect();
                    label.contains("Select file").then_some((y as u16, label))
                })
                .expect("visible confirm label");
            let x = label.find("Select file").expect("visible confirm label") as u16;
            let mouse = MouseEvent {
                x,
                y: button_y,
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
    fn download_in_bordered_modal_accepts_a_click_on_its_visible_label() {
        let screen = bkpr_protocol::Size {
            cols: 44,
            rows: 16,
            cell_width: 9,
            cell_height: 18,
        };
        let width = 38;
        let mut form = PathForm::new("Save attachment", "Download", "手紙.txt".into())
            .with_base(Path::new("/home/alice/Téléchargements"));
        let preferred = form.preferred_size(Size {
            cols: width - 2,
            rows: screen.rows.saturating_sub(2),
            ..screen
        });
        let placement = bkpr_tui_framework::overlay::Placement::centered(
            screen,
            width,
            preferred.rows.saturating_add(2),
        );
        let content = placement.content.size(screen);
        let mut surface = UiSurface::new(content);
        form.paint(
            &mut surface,
            content,
            &Theme::default(),
            &ChromeGraphics::new(None).unwrap(),
            true,
        );
        let (button_y, label) = surface
            .frame
            .rows
            .iter()
            .enumerate()
            .find_map(|(y, row)| {
                let label: String = row.cells.iter().map(|cell| cell.text.as_str()).collect();
                label.contains("[Download]").then_some((y as u16, label))
            })
            .expect("visible action row");
        assert!(label.contains("[Download]"));
        let x = (label.find("Download").expect("visible Download") + 1) as u16;
        let mouse = MouseEvent {
            x,
            y: button_y,
            mouse_buttons: termwiz::input::MouseButtons::LEFT,
            modifiers: termwiz::input::Modifiers::empty(),
        };
        assert_eq!(
            form.mouse(mouse.clone(), MouseAction::Press, MouseButton::Left, true),
            Action::None
        );
        assert_eq!(
            form.mouse(mouse, MouseAction::Release, MouseButton::Left, true),
            Action::Submit("手紙.txt".into())
        );
    }

    #[test]
    fn compact_attachment_prompt_keeps_the_path_field_and_actions_visible() {
        let screen = Size {
            cols: 80,
            rows: 9,
            cell_width: 9,
            cell_height: 18,
        };
        let mut form = PathForm::new("Attach local file", "Select file", "résumé.txt".into());
        let max_content = Size {
            cols: 74,
            rows: 5,
            ..screen
        };
        let preferred = form.preferred_size(max_content);
        let content = Size {
            rows: preferred.rows.min(max_content.rows),
            ..preferred
        };
        let mut surface = UiSurface::new(content);
        form.paint(
            &mut surface,
            content,
            &Theme::default(),
            &ChromeGraphics::new(None).unwrap(),
            true,
        );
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
        assert!(text.contains("résumé.txt"), "{text}");
        assert!(text.contains("Select file"), "{text}");
        assert!(surface.frame.cursor.visible);
        assert!(surface.frame.cursor.y < content.rows);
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
