//! Bkpr's focused name/directory fields, adapted from main's focused.rs and
//! ui.rs::Input (9ad93bd). Backend submission and popup lifetime stay with App.
use crate::keyguide::{self, Action, Context};
use crate::path_completion::{Candidate, Response};
use bkpr_protocol::{KeyEvent, MouseEvent, Size};
use bkpr_tui_framework::dialog::Dialog;
use bkpr_tui_framework::search_list::ListMove;
use bkpr_tui_framework::{
    EditAction, Role, SearchList, SearchListIntent, TextInput, Theme, UiSurface,
};
use std::path::{Path, PathBuf};

const MAX_COMPLETION_ROWS: usize = 6;
fn inherited_hint(directory: &Path) -> String {
    format!("Blank directory keeps: {}", directory.display())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct EditOutcome {
    pub directory_changed: bool,
    pub active_changed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CompletionPhase {
    Idle,
    Loading,
    Ready,
    RemoteUnavailable,
}

#[derive(Debug)]
struct CompletionView {
    list: SearchList<Candidate>,
    phase: CompletionPhase,
    pending_serial: u64,
    query: String,
    explicit: bool,
    truncated: bool,
    len: usize,
    label_width: u16,
}

impl CompletionView {
    fn new() -> Self {
        let mut list = SearchList::suggestions(std::iter::empty::<(Candidate, String)>());
        list.set_fit_end(true);
        Self {
            list,
            phase: CompletionPhase::Idle,
            pending_serial: 0,
            query: String::new(),
            explicit: false,
            truncated: false,
            len: 0,
            label_width: 0,
        }
    }

    fn clear(&mut self) {
        self.list
            .replace_items(std::iter::empty::<(Candidate, String)>());
        self.phase = CompletionPhase::Idle;
        self.pending_serial = 0;
        self.query.clear();
        self.explicit = false;
        self.truncated = false;
        self.len = 0;
        self.label_width = 0;
    }

    fn begin(&mut self, serial: u64, query: String) {
        self.clear();
        self.phase = CompletionPhase::Loading;
        self.pending_serial = serial;
        self.query = query;
    }

    fn apply(&mut self, response: Response) -> bool {
        if self.phase != CompletionPhase::Loading
            || self.pending_serial != response.serial
            || self.query != response.query
        {
            return false;
        }
        let mut len = 0_usize;
        let mut label_width = 0_u16;
        let items = response.candidates.into_iter().map(|candidate| {
            len += 1;
            label_width = label_width.max(
                u16::try_from(bkpr_tui_framework::text_width(&candidate.text)).unwrap_or(u16::MAX),
            );
            let label = candidate.text.clone();
            (candidate, label)
        });
        self.list.replace_items(items);
        self.phase = CompletionPhase::Ready;
        self.truncated = response.truncated;
        self.explicit = false;
        self.len = len;
        self.label_width = label_width;
        true
    }

    fn status(&self) -> Option<&'static str> {
        match self.phase {
            CompletionPhase::Idle => None,
            CompletionPhase::Loading => Some("Completing local directories…"),
            CompletionPhase::RemoteUnavailable => {
                Some("Path completion unavailable on remote sessions · paths resolve there")
            }
            CompletionPhase::Ready if self.list.selected().is_none() && self.truncated => {
                Some("No matches before the search limit · refine the path")
            }
            CompletionPhase::Ready if self.list.selected().is_none() => {
                Some(if self.query.is_empty() {
                    "No recent directories · type an absolute path or glob"
                } else {
                    "No matching directories"
                })
            }
            CompletionPhase::Ready if self.query.is_empty() && self.truncated => {
                Some("Recent directories (search incomplete)")
            }
            CompletionPhase::Ready if self.query.is_empty() => Some("Recent directories"),
            CompletionPhase::Ready if self.truncated => {
                Some("Matching directories (search incomplete)")
            }
            CompletionPhase::Ready => Some("Matching directories on this host"),
        }
    }
}

#[derive(Debug)]
pub struct FormFields {
    pub primary: TextInput,
    pub directory: TextInput,
    pub(crate) primary_label: Option<&'static str>,
    pub(crate) warning: Option<&'static [&'static str]>,
    active_directory: bool,
    inherited_directory: PathBuf,
    inherited_hint: String,
    completion: CompletionView,
}
impl Clone for FormFields {
    /// Preserve editable values; derived completion hints are transient and
    /// restart empty when a submission snapshots the form.
    fn clone(&self) -> Self {
        Self {
            primary: self.primary.clone(),
            directory: self.directory.clone(),
            primary_label: self.primary_label,
            warning: self.warning,
            active_directory: self.active_directory,
            inherited_directory: self.inherited_directory.clone(),
            inherited_hint: self.inherited_hint.clone(),
            completion: CompletionView::new(),
        }
    }
}
impl FormFields {
    pub fn new(value: String, inherited_directory: PathBuf) -> Self {
        Self {
            primary: TextInput::new(value, crate::TEXT_INPUT_LIMIT),
            directory: TextInput::new(String::new(), crate::TEXT_INPUT_LIMIT),
            primary_label: None,
            warning: None,
            active_directory: false,
            inherited_hint: inherited_hint(&inherited_directory),
            inherited_directory,
            completion: CompletionView::new(),
        }
    }
    pub fn inherit_directory(&mut self, directory: PathBuf) {
        self.inherited_hint = inherited_hint(&directory);
        self.inherited_directory = directory;
    }
    pub(crate) fn focus_directory_for_creation(&mut self) {
        self.active_directory = true;
    }
    pub(crate) fn directory_active(&self) -> bool {
        self.active_directory
    }
    pub(crate) fn inherited_directory(&self) -> &Path {
        &self.inherited_directory
    }
    pub(crate) fn begin_completion(&mut self, serial: u64, query: String) {
        self.completion.begin(serial, query);
    }
    pub(crate) fn apply_completion(&mut self, response: Response) -> bool {
        self.completion.apply(response)
    }
    pub(crate) fn cancel_completion(&mut self) {
        self.completion.clear();
    }
    pub(crate) fn disable_completion_for_remote(&mut self) {
        self.completion.clear();
        self.completion.phase = CompletionPhase::RemoteUnavailable;
    }
    pub(crate) fn completion_status(&self) -> Option<&'static str> {
        if !self.active_directory {
            return None;
        }
        self.completion.status()
    }
    fn completion_suggestions(&self) -> Option<(u16, u16)> {
        if !self.active_directory
            || self.completion.phase != CompletionPhase::Ready
            || self.completion.list.selected().is_none()
            || self.completion.len == 0
        {
            return None;
        }
        let rows = self.completion.len.min(MAX_COMPLETION_ROWS) as u16;
        Some((rows, self.completion.label_width))
    }
    pub(crate) fn paint_completion(&mut self, surface: &mut UiSurface, size: Size, theme: &Theme) {
        self.completion.list.paint(surface, size);
        self.completion.list.apply_theme(surface, theme, &[], &[]);
    }
    pub(crate) fn completion_navigation_available(&self) -> bool {
        self.active_directory
            && self.completion.phase == CompletionPhase::Ready
            && self.completion.list.selected().is_some()
    }
    pub(crate) fn navigate_completion(
        &mut self,
        navigation: keyguide::Navigation,
        size: Size,
    ) -> bool {
        if !self.completion_navigation_available() || size.cols == 0 || size.rows == 0 {
            return false;
        }
        self.completion.explicit = true;
        let movement = match navigation {
            keyguide::Navigation::Previous => ListMove::Previous,
            keyguide::Navigation::Next => ListMove::Next,
            keyguide::Navigation::First => ListMove::First,
            keyguide::Navigation::Last => ListMove::Last,
            keyguide::Navigation::PagePrevious => ListMove::PagePrevious,
            keyguide::Navigation::PageNext => ListMove::PageNext,
        };
        let _ = self.completion.list.navigate(movement, size);
        true
    }
    pub(crate) fn accept_completion_for_submit(&mut self) -> bool {
        self.accept_selected_completion(true)
    }
    pub(crate) fn clear_explicit_completion(&mut self) {
        self.completion.explicit = false;
    }
    pub(crate) fn completion_mouse(&mut self, event: &MouseEvent, size: Size) -> bool {
        if !self.active_directory || self.completion.phase != CompletionPhase::Ready {
            return false;
        }
        let before = self.completion.list.selected().cloned();
        let intent = self.completion.list.handle_mouse(event, size);
        if intent == SearchListIntent::Accept {
            return self.accept_selected_completion(false);
        }
        if self.completion.list.selected() != before.as_ref() {
            self.completion.explicit = true;
        }
        false
    }
    fn accept_selected_completion(&mut self, require_explicit: bool) -> bool {
        if !self.active_directory || self.completion.phase != CompletionPhase::Ready {
            return false;
        }
        if require_explicit && !self.completion.explicit {
            return false;
        }
        let Some(candidate) = self.completion.list.selected().cloned() else {
            self.completion.explicit = false;
            return false;
        };
        if candidate.text == self.directory.value {
            self.completion.explicit = false;
            return false;
        }
        let replacement = TextInput::new(candidate.text.clone(), crate::TEXT_INPUT_LIMIT);
        if replacement.error().is_some() || replacement.value != candidate.text {
            self.completion.explicit = false;
            return false;
        }
        self.directory = replacement;
        self.completion.explicit = false;
        true
    }
    pub fn directory(&self) -> PathBuf {
        if self.directory.value.is_empty() {
            self.inherited_directory.clone()
        } else {
            PathBuf::from(&self.directory.value)
        }
    }
    pub(crate) fn edit(
        &mut self,
        event: &KeyEvent,
        creation: bool,
        completion_visible: bool,
    ) -> EditOutcome {
        let context = if creation {
            Context::Create
        } else {
            Context::Edit
        };
        let mut outcome = EditOutcome::default();
        match keyguide::lookup(context, event) {
            Some(Action::CycleField) if creation => {
                self.active_directory = !self.active_directory;
                self.completion.explicit = false;
                outcome.active_changed = true;
            }
            Some(Action::Edit(action)) => {
                if self.active_directory
                    && action == EditAction::Right
                    && completion_visible
                    && event.action == bkpr_protocol::KeyAction::Press
                    && self.directory.cursor >= self.directory.value.len()
                    && self.accept_selected_completion(false)
                {
                    outcome.directory_changed = true;
                    return outcome;
                }
                let changed = self.active_mut().edit(action);
                if changed && self.active_directory {
                    self.completion.explicit = false;
                    outcome.directory_changed = true;
                }
            }
            None if event.modifiers & 14 == 0 => {
                let changed = self.active_mut().insert(&event.text);
                if changed && self.active_directory {
                    self.completion.explicit = false;
                    outcome.directory_changed = true;
                }
            }
            _ => {}
        }
        outcome
    }
    pub(crate) fn paste(&mut self, text: &str) -> bool {
        let changed = self.active_mut().insert(text);
        if changed && self.active_directory {
            self.completion.explicit = false;
            true
        } else {
            false
        }
    }
    fn active_mut(&mut self) -> &mut TextInput {
        if self.active_directory {
            &mut self.directory
        } else {
            &mut self.primary
        }
    }
    /// Build the shared dialog composition for these fields.
    ///
    /// `title`, `creation` and status are provided by the owning form; field
    /// rows reuse the framework input face, dialog margins and content-fit sizing.
    pub(crate) fn dialog<'a>(
        &'a self,
        title: &'a str,
        creation: bool,
        error: Option<&'a str>,
        pending: bool,
    ) -> Dialog<'a> {
        self.dialog_with_warning(title, creation, error, pending, true)
    }

    pub(crate) fn warning_resize_dialog<'a>(
        &'a self,
        title: &'a str,
        creation: bool,
        error: Option<&'a str>,
        pending: bool,
    ) -> Dialog<'a> {
        self.dialog_with_warning(title, creation, error, pending, false)
            .notice(
                "Resize to read the warning before attaching.",
                Role::Warning,
            )
    }

    fn dialog_with_warning<'a>(
        &'a self,
        title: &'a str,
        creation: bool,
        error: Option<&'a str>,
        pending: bool,
        include_warning: bool,
    ) -> Dialog<'a> {
        let enabled = !pending;
        let mut dialog = Dialog::new(title).gap();
        if creation {
            dialog = dialog
                .field(
                    self.primary_label
                        .unwrap_or("Name (blank chooses automatically)"),
                    &self.primary,
                    !self.active_directory && enabled,
                    enabled,
                )
                .gap()
                .field(
                    "Working directory",
                    &self.directory,
                    self.active_directory && enabled,
                    enabled,
                )
                .text(self.inherited_hint.as_str(), Role::Muted);
            if let Some(status) = self.completion_status() {
                dialog = dialog.text(status, Role::Muted);
            }
            if let Some((rows, width)) = self.completion_suggestions() {
                dialog = dialog.suggestions(rows, width);
            }
        } else {
            dialog = dialog.field(
                self.primary_label.unwrap_or("Name"),
                &self.primary,
                enabled,
                enabled,
            );
        }
        if include_warning && let Some(warning) = self.warning {
            dialog = dialog.gap();
            for line in warning {
                dialog = dialog.text(*line, Role::Warning);
            }
        }
        let message = error.or(self.primary.error()).or(self.directory.error());
        if let Some(status) =
            message.or(pending.then_some("Submitting; waiting for backend receipt"))
        {
            dialog = dialog.status(
                status,
                if message.is_some() {
                    Role::Error
                } else {
                    Role::Muted
                },
            );
        }
        dialog
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::KeyAction;
    use bkpr_tui_framework::Rect;
    #[test]
    fn field_switching_keeps_values_and_paste_bound_to_the_active_field() {
        let mut fields = FormFields::new("workspace".into(), "/inherited".into());
        fields.edit(
            &KeyEvent {
                key: "Tab".into(),
                text: String::new(),
                modifiers: 0,
                action: KeyAction::Press,
                unshifted_codepoint: 9,
            },
            true,
            true,
        );
        assert!(fields.paste("/chosen/界"));
        assert_eq!(fields.primary.value, "workspace");
        assert_eq!(fields.directory(), PathBuf::from("/chosen/界"));
        fields.edit(
            &KeyEvent {
                key: "KeyU".into(),
                text: "u".into(),
                modifiers: 2,
                action: KeyAction::Press,
                unshifted_codepoint: 117,
            },
            true,
            true,
        );
        assert_eq!(fields.directory(), PathBuf::from("/inherited"));
    }
    fn paint_dialog(
        fields: &FormFields,
        size: Size,
        creation: bool,
        error: Option<&str>,
        pending: bool,
    ) -> (UiSurface, Rect, Option<Rect>) {
        let dialog = fields.dialog("Create workspace", creation, error, pending);
        let layout = dialog.layout(size);
        let mut surface = UiSurface::new(size);
        let mut place = |_: &mut bkpr_protocol::Frame,
                         _: bkpr_tui_framework::Rect,
                         _: bkpr_tui_framework::dialog::Face| false;
        dialog.paint(&mut surface, &Theme::default(), &layout, None, &mut place);
        (surface, layout.body(), layout.suggestions())
    }

    fn suggestions_rect(
        fields: &FormFields,
        size: Size,
        creation: bool,
        error: Option<&str>,
    ) -> Option<Rect> {
        fields
            .dialog("Create workspace", creation, error, false)
            .layout(size)
            .suggestions()
    }

    #[test]
    fn narrow_create_dialog_keeps_focused_directory_input_visible() {
        let mut fields = FormFields::new("workspace".into(), "/inherited".into());
        fields.focus_directory_for_creation();
        let screen = Size {
            cols: 80,
            rows: 12,
            cell_width: 9,
            cell_height: 18,
        };
        let max_content = Size {
            cols: 74,
            rows: 8,
            ..screen
        };
        for error in [None, Some("Directory unavailable")] {
            let dialog = fields.dialog("Create workspace", true, error, false);
            let content = dialog.preferred_size(max_content);
            let layout = dialog.layout(content);
            assert!(layout.compact(), "{error:?} {layout:?}");
            let (surface, body, _) = paint_dialog(&fields, content, true, error, false);
            assert!(surface.frame.cursor.visible, "{error:?}");
            assert!(
                surface.frame.cursor.y >= body.y && surface.frame.cursor.y < body.y + body.height,
                "{error:?}: cursor outside visible body"
            );
            let text = surface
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
            assert!(text.contains("Working directory"), "{error:?}: {text}");
        }
    }

    #[test]
    fn dialog_keeps_both_fields_focus_and_status_in_content_fit_layout() {
        let mut fields = FormFields::new("workspace".into(), "/inherited".into());
        fields.active_directory = true;
        let max = Size {
            cols: 60,
            rows: 14,
            cell_width: 9,
            cell_height: 18,
        };
        let preferred = fields
            .dialog("Create workspace", true, None, false)
            .preferred_size(max);
        let (surface, body, _) = paint_dialog(&fields, preferred, true, None, false);
        assert!(surface.frame.cursor.visible);
        assert!(surface.frame.cursor.y > body.y);
        assert!(surface.frame.cursor.y < preferred.rows);
        let with_error = fields
            .dialog(
                "Create workspace",
                true,
                Some("Directory unavailable"),
                false,
            )
            .preferred_size(max);
        let (surface, _, _) = paint_dialog(
            &fields,
            with_error,
            true,
            Some("Directory unavailable"),
            false,
        );
        assert!(surface.frame.cursor.visible);
        let painted: String = surface
            .frame
            .rows
            .iter()
            .flat_map(|row| row.cells.iter().map(|cell| cell.text.as_str()))
            .collect();
        assert!(painted.contains("Directory unavailable"));
    }
    #[cfg(unix)]
    #[test]
    fn blank_directory_preserves_inherited_non_utf8_path_bytes() {
        use std::os::unix::ffi::OsStringExt;
        let directory = PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/dir-\xff".to_vec()));
        let fields = FormFields::new(String::new(), directory.clone());
        let size = Size {
            cols: 60,
            rows: 9,
            cell_width: 9,
            cell_height: 18,
        };
        let (surface, _, _) = paint_dialog(&fields, size, true, None, false);
        assert!(surface.frame.cursor.visible);
        assert!(fields.directory.value.is_empty());
        assert_eq!(fields.directory(), directory);
    }

    fn ready_fields(value: &str, candidates: &[&str]) -> FormFields {
        let mut fields = FormFields::new("workspace".into(), "/inherited".into());
        fields.focus_directory_for_creation();
        fields.directory = TextInput::new(value.into(), crate::TEXT_INPUT_LIMIT);
        fields.begin_completion(7, value.into());
        assert!(
            fields.apply_completion(Response {
                serial: 7,
                query: value.into(),
                candidates: candidates
                    .iter()
                    .map(|text| Candidate {
                        text: (*text).into(),
                    })
                    .collect(),
                truncated: false,
            })
        );
        fields
    }

    fn key(name: &str, text: &str, modifiers: u16) -> KeyEvent {
        KeyEvent {
            key: name.into(),
            text: text.into(),
            modifiers,
            action: KeyAction::Press,
            unshifted_codepoint: 0,
        }
    }

    #[test]
    fn creation_focuses_directory_and_tab_still_cycles_fields() {
        let mut fields = FormFields::new("workspace".into(), "/inherited".into());
        fields.focus_directory_for_creation();
        assert!(fields.directory_active());
        let outcome = fields.edit(&key("Tab", "", 0), true, true);
        assert!(outcome.active_changed);
        assert!(!fields.directory_active());
        let outcome = fields.edit(&key("Tab", "", 0), true, true);
        assert!(outcome.active_changed);
        assert!(fields.directory_active());
        assert_eq!(fields.primary.value, "workspace");
        assert_eq!(fields.directory(), PathBuf::from("/inherited"));
    }

    #[test]
    fn completion_requires_explicit_choice_for_enter_and_preserves_blank_directory() {
        let size = Size {
            cols: 60,
            rows: 14,
            cell_width: 9,
            cell_height: 18,
        };
        let mut fields = ready_fields("", &["/tmp/recent-a", "/tmp/recent-b"]);
        assert_eq!(fields.completion_status(), Some("Recent directories"));
        assert!(!fields.accept_completion_for_submit());
        assert_eq!(fields.directory(), PathBuf::from("/inherited"));
        assert!(fields.navigate_completion(keyguide::Navigation::Next, size));
        assert!(fields.accept_completion_for_submit());
        assert_eq!(fields.directory(), PathBuf::from("/tmp/recent-b"));
        assert_eq!(fields.primary.value, "workspace");
        assert!(!fields.accept_completion_for_submit());
        assert_eq!(fields.directory(), PathBuf::from("/tmp/recent-b"));
    }

    #[test]
    fn right_arrow_at_end_accepts_selected_completion_without_touching_name() {
        let mut fields = ready_fields("/tmp/al", &["/tmp/alpha/"]);
        let outcome = fields.edit(&key("ArrowRight", "", 0), true, true);
        assert!(outcome.directory_changed);
        assert_eq!(fields.directory.value, "/tmp/alpha/");
        assert_eq!(fields.primary.value, "workspace");

        let mut fields = ready_fields("/tmp/al", &["/tmp/alpha/"]);
        fields.directory.cursor = 0;
        let outcome = fields.edit(&key("ArrowRight", "", 0), true, true);
        assert!(!outcome.directory_changed);
        assert_eq!(fields.directory.value, "/tmp/al");
        assert_eq!(fields.directory.cursor, 1);
    }

    #[test]
    fn completion_mouse_accepts_the_painted_row_and_remote_disables_listing() {
        let size = Size {
            cols: 60,
            rows: 14,
            cell_width: 9,
            cell_height: 18,
        };
        let mut fields = ready_fields("/tmp/a", &["/tmp/alpha/", "/tmp/beta/"]);
        let event = MouseEvent {
            x: 0.0,
            y: 1.0,
            button: bkpr_protocol::MouseButton::Left,
            action: bkpr_protocol::MouseAction::Press,
            modifiers: 0,
        };
        assert!(fields.completion_mouse(&event, size));
        assert_eq!(fields.directory.value, "/tmp/beta/");

        fields.disable_completion_for_remote();
        assert!(fields.completion_status().unwrap().contains("remote"));
        assert_eq!(suggestions_rect(&fields, size, true, None), None);
        assert!(!fields.accept_completion_for_submit());
        assert!(!fields.completion_mouse(&event, size));
    }

    #[test]
    fn completion_staleness_list_geometry_and_frame_painting() {
        let size = Size {
            cols: 60,
            rows: 14,
            cell_width: 9,
            cell_height: 18,
        };
        let mut fields = ready_fields("/tmp/a", &["/tmp/alpha/", "/tmp/alphabet/"]);
        let rect = suggestions_rect(&fields, size, true, None).expect("suggestion slot");
        assert_eq!(
            rect,
            Rect {
                x: 1,
                y: 10,
                width: 60 - 2,
                height: 2,
            }
        );
        let with_error = suggestions_rect(&fields, size, true, Some("error"))
            .expect("error status leaves room in this height");
        assert_eq!(with_error.height, 2);
        assert_eq!(suggestions_rect(&fields, size, false, None), None);
        let list_size = Size {
            cols: rect.width,
            rows: rect.height,
            ..size
        };
        let mut surface = UiSurface::new(list_size);
        fields.paint_completion(&mut surface, list_size, &Theme::default());
        assert!(!surface.frame.cursor.visible);
        let painted: String = surface.frame.rows[0]
            .cells
            .iter()
            .map(|cell| cell.text.as_str())
            .collect();
        assert!(painted.trim_end().starts_with("/tmp/alpha/"));
        assert_eq!(
            fields
                .completion
                .list
                .selected()
                .map(|candidate| candidate.text.as_str()),
            Some("/tmp/alpha/")
        );

        fields.begin_completion(8, "/tmp/al".into());
        assert!(!fields.apply_completion(Response {
            serial: 7,
            query: "/tmp/a".into(),
            candidates: vec![Candidate {
                text: "/stale/".into()
            }],
            truncated: false,
        }));
        assert_eq!(suggestions_rect(&fields, size, true, None), None);
        assert_eq!(
            fields.completion_status(),
            Some("Completing local directories…")
        );
    }

    #[test]
    fn suggestion_slot_only_appears_when_the_content_fit_layout_has_room() {
        let fields = ready_fields("/tmp/a", &["/tmp/alpha/"]);
        for rows in [0, 1, 6, 7] {
            let size = Size {
                cols: 60,
                rows,
                cell_width: 9,
                cell_height: 18,
            };
            assert_eq!(
                suggestions_rect(&fields, size, true, None),
                None,
                "rows {rows}"
            );
        }
        let size = Size {
            cols: 60,
            rows: 8,
            cell_width: 9,
            cell_height: 18,
        };
        assert_eq!(
            suggestions_rect(&fields, size, true, None),
            Some(Rect {
                x: 1,
                y: 7,
                width: 58,
                height: 1,
            })
        );
        assert_eq!(suggestions_rect(&fields, size, true, Some("error")), None);
        let with_error = Size { rows: 9, ..size };
        assert_eq!(
            suggestions_rect(&fields, with_error, true, Some("error")),
            Some(Rect {
                x: 1,
                y: 7,
                width: 58,
                height: 1,
            })
        );
    }

    #[test]
    fn page_navigation_uses_the_visible_list_height_and_right_repeat_never_accepts() {
        let size = Size {
            cols: 60,
            rows: 14,
            cell_width: 9,
            cell_height: 18,
        };
        let candidates = [
            "/a/1", "/a/2", "/a/3", "/a/4", "/a/5", "/a/6", "/a/7", "/a/8", "/a/9",
        ];
        let mut fields = ready_fields("/a", &candidates);
        let list = Size {
            cols: 40,
            rows: 3,
            ..size
        };
        assert!(fields.navigate_completion(keyguide::Navigation::PageNext, list));
        assert_eq!(
            fields.completion.list.selected().map(|c| c.text.as_str()),
            Some("/a/4")
        );
        let mut fields = ready_fields("/a", &candidates);
        assert!(
            !fields
                .edit(&key("ArrowRight", "", 0), true, false)
                .directory_changed
        );
        assert_eq!(fields.directory.value, "/a");
        let mut repeat = key("ArrowRight", "", 0);
        repeat.action = KeyAction::Repeat;
        assert!(!fields.edit(&repeat, true, true).directory_changed);
        assert_eq!(fields.directory.value, "/a");
        assert_eq!(fields.directory.cursor, "/a".len());
    }
}
