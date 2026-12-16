//! Bkpr's focused name/directory fields, adapted from main's focused.rs and
//! ui.rs::Input (9ad93bd). Backend submission and popup lifetime stay with App.
use crate::keyguide::{self, Action, Context};
use crate::path_completion::{Candidate, Response};
use bkpr_protocol::{Cursor, KeyEvent, MouseEvent, Size};
use bkpr_tui_framework::search_list::ListMove;
use bkpr_tui_framework::{
    EditAction, Rect, Role, RoleSpan, SearchList, SearchListIntent, TextInput, Theme, UiSurface,
};
use std::path::{Path, PathBuf};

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
}

impl CompletionView {
    fn new() -> Self {
        Self {
            list: SearchList::suggestions(std::iter::empty::<(Candidate, String)>()),
            phase: CompletionPhase::Idle,
            pending_serial: 0,
            query: String::new(),
            explicit: false,
            truncated: false,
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
        let items = response.candidates.into_iter().map(|candidate| {
            let label = candidate.text.clone();
            (candidate, label)
        });
        self.list.replace_items(items);
        self.phase = CompletionPhase::Ready;
        self.truncated = response.truncated;
        self.explicit = false;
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
            CompletionPhase::Ready if self.query.is_empty() => {
                Some("Recent directories · ↑↓ choose · Enter/→ accept")
            }
            CompletionPhase::Ready if self.truncated => {
                Some("Matching directories (search incomplete) · ↑↓ choose · Enter/→ accept")
            }
            CompletionPhase::Ready => {
                Some("Matching directories on this host · ↑↓ choose · Enter/→ accept")
            }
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
            inherited_directory,
            completion: CompletionView::new(),
        }
    }
    pub fn inherit_directory(&mut self, directory: PathBuf) {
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
    pub(crate) fn completion_rect(
        &self,
        size: Size,
        creation: bool,
        error: Option<&str>,
        pending: bool,
    ) -> Option<Rect> {
        if !creation
            || !self.active_directory
            || self.completion.phase != CompletionPhase::Ready
            || self.completion.list.selected().is_none()
        {
            return None;
        }
        let message = error.or(self.primary.error()).or(self.directory.error());
        let status_rows = u16::from(message.is_some() || pending);
        if size.rows < 6 + status_rows {
            return None;
        }
        let top = 7;
        let bottom = size.rows.saturating_sub(status_rows);
        if size.cols == 0 || bottom <= top {
            return None;
        }
        Some(Rect {
            x: 0,
            y: top,
            width: size.cols,
            height: bottom - top,
        })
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
    pub(crate) fn warning_fits(&self, size: Size) -> bool {
        self.warning.is_some_and(|lines| {
            lines.len() <= usize::from(size.rows.saturating_sub(4))
                && lines
                    .iter()
                    .all(|line| bkpr_tui_framework::text_width(line) <= usize::from(size.cols))
        })
    }

    pub fn paint(
        &self,
        surface: &mut UiSurface,
        size: Size,
        title: &str,
        creation: bool,
        error: Option<&str>,
        pending: bool,
    ) {
        let width = size.cols;
        let message = error.or(self.primary.error()).or(self.directory.error());
        let status = message.or(pending.then_some("Submitting; waiting for backend receipt"));
        let status_rows = u16::from(status.is_some());
        let mut lines = Vec::new();
        let mut row = |y: u16, text: String, selected: bool| {
            if y < size.rows {
                lines.push((
                    Rect {
                        x: 0,
                        y,
                        width,
                        height: 1,
                    },
                    text,
                    selected,
                ));
            }
        };
        let tiny = size.rows < 3 + status_rows;
        if !tiny {
            row(0, title.into(), false);
        }
        let compact = creation && size.rows < 6 + status_rows;
        let showing_directory = creation && compact && self.active_directory;
        let field_y = if tiny {
            0
        } else if creation && !compact && self.active_directory {
            4
        } else {
            2
        };
        let visible_width = width.saturating_sub(2) as usize;
        let (first, first_column) = if showing_directory {
            self.directory.visible(visible_width)
        } else {
            self.primary.visible(visible_width)
        };
        if !tiny {
            row(
                1,
                if showing_directory {
                    "Working directory".into()
                } else if let Some(label) = self.primary_label {
                    label.into()
                } else if creation {
                    "Name (blank chooses automatically)".into()
                } else {
                    "Name".into()
                },
                false,
            );
        }
        row(
            if tiny { 0 } else { 2 },
            format!("  {first}"),
            !pending && (!self.active_directory || showing_directory),
        );
        let mut column = first_column;
        if creation && !compact {
            let (directory, directory_column) = self.directory.visible(visible_width);
            row(3, "Working directory".into(), false);
            row(
                4,
                format!("  {directory}"),
                !pending && self.active_directory,
            );
            row(
                5,
                format!(
                    "Blank directory keeps: {}",
                    self.inherited_directory.display()
                ),
                false,
            );
            if self.active_directory {
                column = directory_column;
            }
            if let Some(status) = self.completion_status() {
                row(6, status.into(), false);
            }
        }
        if let Some(warning) = self.warning {
            if self.warning_fits(size) {
                for (offset, line) in warning.iter().enumerate() {
                    row(3 + offset as u16, (*line).into(), false);
                }
            } else if size.rows >= 5 {
                row(
                    3,
                    "Resize to read the warning before attaching.".into(),
                    false,
                );
            }
        }
        if size.rows > 1
            && let Some(status) = status
        {
            row(size.rows - 1, status.into(), false);
        }
        surface.paint(
            size,
            lines,
            (!pending && width > 0 && size.rows > 0).then_some(Cursor {
                x: (column as u16)
                    .saturating_add(2)
                    .min(width.saturating_sub(1)),
                y: field_y,
                visible: true,
                blinking: true,
                shape: bkpr_protocol::CursorShape::Bar,
                color: None,
            }),
        );
    }

    pub(crate) fn apply_theme(
        &self,
        surface: &mut UiSurface,
        theme: &Theme,
        creation: bool,
        error: Option<&str>,
        pending: bool,
    ) {
        let size = surface.frame.size;
        let message = error.or(self.primary.error()).or(self.directory.error());
        let status_rows = u16::from(message.is_some() || pending);
        let tiny = size.rows < 3 + status_rows;
        let compact = creation && size.rows < 6 + status_rows;
        let mut spans = Vec::with_capacity(7);
        let mut row = |y: u16, role| {
            if y < size.rows {
                spans.push(RoleSpan {
                    rect: Rect {
                        x: 0,
                        y,
                        width: size.cols,
                        height: 1,
                    },
                    role,
                });
            }
        };
        if !tiny {
            row(0, Role::Title);
            row(1, Role::Muted);
        }
        row(
            if tiny { 0 } else { 2 },
            if pending { Role::Muted } else { Role::Panel },
        );
        if creation && !compact {
            row(3, Role::Muted);
            row(4, if pending { Role::Muted } else { Role::Panel });
            row(5, Role::Muted);
            row(6, Role::Muted);
        }
        if self.warning.is_some() {
            for y in 3..size.rows.saturating_sub(1) {
                row(y, Role::Warning);
            }
        }
        if size.rows > 1 && status_rows != 0 {
            row(
                size.rows - 1,
                if message.is_some() {
                    Role::Error
                } else {
                    Role::Muted
                },
            );
        }
        surface.apply_theme(theme, Role::Panel, &spans);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::KeyAction;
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
    #[test]
    fn six_rows_show_both_fields_unless_real_status_needs_the_last_row() {
        let mut fields = FormFields::new("workspace".into(), "/inherited".into());
        fields.active_directory = true;
        let size = Size {
            cols: 60,
            rows: 6,
            cell_width: 9,
            cell_height: 18,
        };
        let mut surface = UiSurface::new(size);
        fields.paint(&mut surface, size, "Create workspace", true, None, false);
        assert_eq!(surface.frame.cursor.y, 4);
        fields.paint(
            &mut surface,
            size,
            "Create workspace",
            true,
            Some("Directory unavailable"),
            false,
        );
        assert_eq!(surface.frame.cursor.y, 2);
        assert!(surface.frame.cursor.visible);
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
        let mut surface = UiSurface::new(size);
        fields.paint(
            &mut surface,
            size,
            "Create terminal window",
            true,
            None,
            false,
        );
        fields.apply_theme(&mut surface, &Theme::default(), true, None, false);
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
        assert_eq!(
            fields.completion_status(),
            Some("Recent directories · ↑↓ choose · Enter/→ accept")
        );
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
        assert!(fields.completion_rect(size, true, None, false).is_none());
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
        assert_eq!(
            fields.completion_rect(size, true, None, false),
            Some(Rect {
                x: 0,
                y: 7,
                width: 60,
                height: 7,
            })
        );
        assert_eq!(
            fields.completion_rect(size, true, Some("error"), false),
            Some(Rect {
                x: 0,
                y: 7,
                width: 60,
                height: 6,
            })
        );
        assert_eq!(fields.completion_rect(size, false, None, false), None);
        let list_size = Size {
            cols: 60,
            rows: 2,
            ..size
        };
        let mut surface = UiSurface::new(list_size);
        fields.paint_completion(&mut surface, list_size, &Theme::default());
        assert!(!surface.frame.cursor.visible);
        let painted: String = surface.frame.rows[0]
            .cells
            .iter()
            .take(11)
            .map(|cell| cell.text.as_str())
            .collect();
        assert_eq!(painted, "/tmp/alpha/");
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
        assert!(fields.completion_rect(size, true, None, false).is_none());
        assert_eq!(
            fields.completion_status(),
            Some("Completing local directories…")
        );
    }

    #[test]
    fn completion_rect_handles_short_forms_without_subtracting_below_the_list_origin() {
        let fields = ready_fields("/tmp/a", &["/tmp/alpha/"]);
        for rows in [0, 1, 6, 7] {
            let size = Size {
                cols: 60,
                rows,
                cell_width: 9,
                cell_height: 18,
            };
            assert_eq!(
                fields.completion_rect(size, true, None, false),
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
            fields.completion_rect(size, true, None, false),
            Some(Rect {
                x: 0,
                y: 7,
                width: 60,
                height: 1,
            })
        );
        assert_eq!(
            fields.completion_rect(size, true, Some("error"), false),
            None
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
