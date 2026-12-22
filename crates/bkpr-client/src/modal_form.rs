//! Shared dialog composition for modal forms. Application submission and
//! lifetime stay with `App`; geometry, wrapping and control painting come from
//! `bkpr_tui_framework::dialog`.

use crate::controller::{Form, FormKind, SidebarTarget, project_details};
use crate::form_fields::FormFields;
use bkpr_protocol::*;
use bkpr_tui_framework::button::ChoiceLabels;
use bkpr_tui_framework::dialog::{self, Dialog, Face};
use bkpr_tui_framework::window::wrap_cells;
use bkpr_tui_framework::{Rect, Role, Theme, UiSurface};
use std::path::PathBuf;

struct Projection<'a> {
    kind: &'a FormKind,
    fields: &'a FormFields,
    error: Option<&'a str>,
    pending: Option<&'a str>,
    ambiguous: bool,
    selection: usize,
    restore: Option<&'a str>,
    target: Option<&'a (SidebarTarget, u64)>,
    registry: &'a RegistrySnapshot,
}

impl Projection<'_> {
    fn pending_active(&self) -> bool {
        self.pending.is_some() || self.ambiguous
    }
}

fn projection<'a>(form: &'a Form, registry: &'a RegistrySnapshot) -> Projection<'a> {
    Projection {
        kind: &form.kind,
        fields: &form.fields,
        error: form.error.as_deref(),
        pending: form.pending.as_deref(),
        ambiguous: form.ambiguous,
        selection: form.selection,
        restore: form.restore.as_deref(),
        target: form.target.as_ref(),
        registry,
    }
}

fn uses_fields(kind: &FormKind) -> bool {
    matches!(
        kind,
        FormKind::CreateWorkspace
            | FormKind::CreateWindow
            | FormKind::CreateDisplay { .. }
            | FormKind::RenameWorkspace
            | FormKind::RenameWindow
            | FormKind::RenamePane
    )
}

pub(crate) fn title(kind: &FormKind) -> &'static str {
    match kind {
        FormKind::CreateWorkspace => "Create workspace",
        FormKind::CreateWindow => "Create terminal window",
        FormKind::CreateDisplay { managed: true, .. } => "Launch graphical app",
        FormKind::CreateDisplay { managed: false, .. } => "Attach external display",
        FormKind::CloseDisplay { .. } => {
            "Close display? Managed apps stop; external sources stay running."
        }
        FormKind::DisplayControl { .. } => "Grant exclusive control to an agent",
        FormKind::RenameWorkspace => "Rename workspace",
        FormKind::RenameWindow => "Rename window",
        FormKind::RenamePane => "Rename pane",
        FormKind::TerminatePane => "Close terminal and its owned processes?",
        FormKind::ReopenPane { .. } => "Open a new shell here",
        FormKind::CloseWorkspace => "Close workspace, all its windows and owned terminals?",
        FormKind::CloseWindow => "Close window and all its owned terminals?",
        FormKind::StopSession(_) => "Stop session, keep recovery?",
        FormKind::ConfirmClipboardPaths(_) => "Attach these paths from this computer?",
        FormKind::ProjectDetails => "Focused project",
    }
}

fn destructive(kind: &FormKind) -> bool {
    matches!(
        kind,
        FormKind::TerminatePane
            | FormKind::CloseDisplay { .. }
            | FormKind::CloseWorkspace
            | FormKind::CloseWindow
            | FormKind::StopSession(_)
    )
}

fn marker(selected: bool) -> &'static str {
    if selected { "▸" } else { " " }
}

fn display_holder(control: &bkpr_protocol::display::DisplayControl) -> &str {
    match &control.holder {
        Some(bkpr_protocol::display::DisplayController::Agent { agent }) => {
            agent.launch_id.as_str()
        }
        Some(bkpr_protocol::display::DisplayController::Attachment { .. }) => "user attachment",
        None => "none",
    }
}

fn target_name<'a>(p: &Projection<'a>) -> Option<&'a str> {
    match p.target.map(|(target, _)| target) {
        Some(SidebarTarget::Workspace(id)) => p
            .registry
            .workspaces
            .iter()
            .find(|workspace| &workspace.id == id)
            .map(|workspace| workspace.name.as_str()),
        Some(SidebarTarget::Window { workspace, window }) => p
            .registry
            .workspaces
            .iter()
            .find(|entry| &entry.id == workspace)
            .and_then(|workspace| workspace.windows.iter().find(|entry| &entry.id == window))
            .map(|window| window.name.as_str()),
        Some(SidebarTarget::Pane { pane, .. }) => p
            .registry
            .panes
            .iter()
            .find(|entry| &entry.id == pane)
            .map(|pane| pane.title.as_str()),
        None => p
            .restore
            .and_then(|id| p.registry.panes.iter().find(|pane| pane.id == id))
            .map(|pane| pane.title.as_str()),
    }
}

fn project_details_for(restore: Option<&str>, registry: &RegistrySnapshot) -> Vec<String> {
    let Some(pane) = restore.and_then(|id| registry.panes.iter().find(|pane| pane.id == id)) else {
        return vec!["Focused pane is unavailable".into()];
    };
    project_details(pane.project.as_ref())
}

fn raw_project_details(p: &Projection<'_>) -> Vec<String> {
    project_details_for(p.restore, p.registry)
}

const WAITING_RECEIPT: &str = "Waiting for backend receipt; accepted work continues independently";

fn status_for<'a>(p: &Projection<'a>) -> Option<(&'a str, Role)> {
    let status = p.error.or(p.pending.map(|_| WAITING_RECEIPT))?;
    let role = if p.error.is_some() {
        Role::Error
    } else if p.ambiguous {
        Role::Warning
    } else {
        Role::Muted
    };
    Some((status, role))
}

fn build<'a>(p: &Projection<'a>) -> Dialog<'a> {
    let kind = p.kind;
    if uses_fields(kind) {
        return p.fields.dialog(
            title(kind),
            kind.has_directory(),
            p.error,
            p.pending_active(),
        );
    }
    let mut dialog = Dialog::new(title(kind));
    if destructive(kind) {
        dialog = dialog.title_role(Role::Warning);
    }
    if !matches!(kind, FormKind::ProjectDetails) {
        dialog = dialog.gap();
    }
    match kind {
        FormKind::ReopenPane { cwd, .. } => {
            dialog = dialog
                .text(
                    "A fresh shell replaces this layout leaf; the old record remains.",
                    Role::Base,
                )
                .text(
                    format!(
                        "{} Retained directory: {}",
                        marker(p.selection == 0),
                        cwd.display()
                    ),
                    if p.selection == 0 {
                        Role::Selected
                    } else {
                        Role::Base
                    },
                )
                .text(
                    format!(
                        "{} Default launch directory: {}",
                        marker(p.selection == 1),
                        p.fields.primary.value
                    ),
                    if p.selection == 1 {
                        Role::Selected
                    } else {
                        Role::Base
                    },
                )
                .text("No old program or conversation is resumed", Role::Base);
        }
        FormKind::DisplayControl {
            control, agents, ..
        } => {
            let holder = display_holder(control);
            dialog = dialog
                .text(format!("Current controller: {holder}"), Role::Base)
                .gap();
            for (index, (label, _)) in agents.iter().enumerate() {
                let selected = index == p.selection;
                dialog = dialog.text(
                    format!("{} {label}", marker(selected)),
                    if selected { Role::Selected } else { Role::Base },
                );
            }
        }
        FormKind::ConfirmClipboardPaths(paths) => {
            dialog = dialog.text(format!("{} offered files", paths.len()), Role::Base);
            for (_, path) in paths.iter() {
                dialog = dialog.text(path.clone(), Role::Base);
            }
            if let Some(labels) = kind.choices() {
                dialog = dialog.gap().choices(labels);
            }
        }
        FormKind::StopSession(target) => {
            dialog = dialog
                .text(format!("Session: {}", target.session.name), Role::Base)
                .text(
                    format!("Host: {}", target.host.as_deref().unwrap_or("local")),
                    Role::Base,
                )
                .gap();
            for line in [
                "All programs in this session stop.",
                "Every client attached to this session disconnects.",
                "Saved layout, directories and supported harness recovery intent remain.",
                "The host daemon and other sessions keep running.",
            ] {
                dialog = dialog.text(line, Role::Base);
            }
            if let Some(labels) = kind.choices() {
                dialog = dialog.gap().choices(labels);
            }
        }
        FormKind::ProjectDetails => {
            for detail in raw_project_details(p) {
                dialog = dialog.text(detail, Role::Base);
            }
        }
        _ => {
            if let Some(name) = target_name(p) {
                dialog = dialog.text(name.to_owned(), Role::Base);
            }
            if let Some(labels) = kind.choices() {
                dialog = dialog.gap().choices(labels);
            }
        }
    }
    if let Some((status, role)) = status_for(p) {
        dialog = dialog.status(status, role);
    }
    dialog
}

fn clipboard_dialog<'a>(paths: &'a [(PathBuf, String)]) -> Dialog<'a> {
    let mut dialog = Dialog::new("Attach these paths from this computer?")
        .gap()
        .text(format!("{} offered files", paths.len()), Role::Base);
    for (_, path) in paths.iter() {
        dialog = dialog.text(path.clone(), Role::Base);
    }
    dialog.gap().choices(ChoiceLabels {
        cancel: "Cancel",
        affirm: "Attach",
    })
}

/// Preferred content-area size for a form modal, clamped to `max`.
pub(crate) fn preferred_size(form: &Form, registry: &RegistrySnapshot, max: Size) -> Size {
    let p = projection(form, registry);
    build(&p).preferred_size(max)
}

/// Content-local suggestion-list rectangle for the current directory form.
pub(crate) fn completion_rect(form: &Form, size: Size) -> Option<Rect> {
    if !form.kind.has_directory() {
        return None;
    }
    form.fields
        .dialog(
            title(&form.kind),
            true,
            form.error.as_deref(),
            form.pending.is_some() || form.ambiguous,
        )
        .layout(size)
        .suggestions()
}

/// Whether the provided content area can display every clipboard path.
pub(crate) fn clipboard_paths_visible(size: Size, paths: &[(PathBuf, String)]) -> bool {
    clipboard_dialog(paths).layout(size).complete()
}

/// Whether the selected chooser alternative is fully reviewable at `size`.
pub(crate) fn selection_reviewable(form: &Form, size: Size, _registry: &RegistrySnapshot) -> bool {
    match &form.kind {
        FormKind::DisplayControl {
            control, agents, ..
        } => {
            let Some((label, _)) = agents.get(form.selection) else {
                return false;
            };
            let header = format!("Current controller: {}", display_holder(control));
            Dialog::new("Grant exclusive control to an agent")
                .title_role(Role::Title)
                .gap()
                .text(header, Role::Base)
                .gap()
                .text(format!("▸ {label}"), Role::Selected)
                .layout(size)
                .complete()
        }
        FormKind::ReopenPane { cwd, .. } => {
            let selected = match form.selection {
                0 => format!("▸ Retained directory: {}", cwd.display()),
                _ => format!("▸ Default launch directory: {}", form.fields.primary.value),
            };
            Dialog::new("Open a new shell here")
                .gap()
                .text(selected, Role::Selected)
                .layout(size)
                .complete()
        }
        _ => true,
    }
}

/// Enabled state for the shared cancellation/confirmation buttons.
pub(crate) fn choices_enabled(
    form: &Form,
    size: Size,
    read_only: bool,
    registry: &RegistrySnapshot,
) -> [bool; 2] {
    let visible = match &form.kind {
        FormKind::ConfirmClipboardPaths(_) => {
            let p = projection(form, registry);
            build(&p).layout(size).complete()
        }
        kind if destructive(kind) => {
            let p = projection(form, registry);
            build(&p).layout(size).complete()
        }
        _ => true,
    };
    [form.can_dismiss(), form.can_affirm(read_only) && visible]
}

/// Number of selectable/scrollable detail rows in the current modal.
pub(crate) fn selection_count(form: &Form, size: Size, registry: &RegistrySnapshot) -> usize {
    match &form.kind {
        FormKind::ProjectDetails => {
            let p = projection(form, registry);
            let width = dialog::body_width(size.cols);
            raw_project_details(&p)
                .into_iter()
                .map(|detail| wrap_cells(&detail, width).count())
                .sum()
        }
        FormKind::ReopenPane { .. } => 2,
        FormKind::DisplayControl { agents, .. } => agents.len(),
        _ => 0,
    }
}

/// Visible body rows for paging the current modal's scrollable content.
pub(crate) fn page_rows(form: &Form, size: Size, registry: &RegistrySnapshot) -> usize {
    let p = projection(form, registry);
    let layout = build(&p).layout(size);
    let mut rows = layout.body().height;
    if let FormKind::DisplayControl { control, .. } = &form.kind {
        let width = dialog::body_width(size.cols);
        let header = format!("Current controller: {}", display_holder(control));
        let header_rows = u16::try_from(wrap_cells(&header, width).count())
            .unwrap_or(u16::MAX)
            .saturating_add(if layout.compact() { 0 } else { 2 });
        rows = rows.saturating_sub(header_rows);
    }
    usize::from(rows.max(1))
}

/// Paint the complete modal form with shared dialog components.
///
/// Returns whether every requested element fit without clipping. `place`
/// receives content-local field/action faces and may return false for plain mode.
pub(crate) fn paint(
    surface: &mut UiSurface,
    theme: &Theme,
    size: Size,
    form: &mut Form,
    registry: &RegistrySnapshot,
    read_only: bool,
    place: &mut dyn FnMut(&mut Frame, Rect, Face) -> bool,
) -> bool {
    let has_choices = form.kind.choices().is_some();
    let enabled = choices_enabled(form, size, read_only, registry);
    let selection_blocked = matches!(
        form.kind,
        FormKind::DisplayControl { .. } | FormKind::ReopenPane { .. }
    ) && !selection_reviewable(form, size, registry);
    if matches!(form.kind, FormKind::ProjectDetails) {
        let (error, pending, ambiguous, selection, restore) = (
            form.error.as_deref(),
            form.pending.as_deref(),
            form.ambiguous,
            form.selection,
            form.restore.as_deref(),
        );
        let status = error.or(pending.map(|_| WAITING_RECEIPT)).map(|status| {
            (
                status.to_owned(),
                if error.is_some() {
                    Role::Error
                } else if ambiguous {
                    Role::Warning
                } else {
                    Role::Muted
                },
            )
        });
        let raw = project_details_for(restore, registry);
        let width = dialog::body_width(size.cols);
        let lines: Vec<String> = raw
            .iter()
            .flat_map(|detail| wrap_cells(detail, width))
            .collect();
        let make = |visible: &[String], status: &Option<(String, Role)>| {
            let mut dialog = Dialog::new("Focused project");
            for line in visible {
                dialog = dialog.text(line.clone(), Role::Base);
            }
            if let Some((status, role)) = status {
                dialog = dialog.status(status.clone(), *role);
            }
            dialog
        };
        let full = make(&lines, &status);
        let full_layout = full.layout(size);
        let capacity = usize::from(full_layout.body().height);
        let start = selection.min(lines.len().saturating_sub(1));
        let end = (start + capacity).min(lines.len());
        let visible = if start < end { &lines[start..end] } else { &[] };
        let dialog = make(visible, &status);
        let layout = dialog.layout(size);
        dialog.paint(surface, theme, &layout, None, place);
        return layout.complete();
    }
    if let FormKind::DisplayControl {
        control, agents, ..
    } = &form.kind
    {
        let (error, pending, ambiguous, selection) = (
            form.error.as_deref(),
            form.pending.as_deref(),
            form.ambiguous,
            form.selection,
        );
        let status = error.or(pending.map(|_| WAITING_RECEIPT)).map(|status| {
            (
                status.to_owned(),
                if error.is_some() {
                    Role::Error
                } else if ambiguous {
                    Role::Warning
                } else {
                    Role::Muted
                },
            )
        });
        let header = format!("Current controller: {}", display_holder(control));
        let width = dialog::body_width(size.cols);
        let labels: Vec<String> = agents
            .iter()
            .enumerate()
            .map(|(index, (label, _))| format!("{} {label}", marker(index == selection)))
            .collect();
        let make =
            |show_header: bool, visible: &[(usize, String)], status: &Option<(String, Role)>| {
                let mut dialog = Dialog::new("Grant exclusive control to an agent")
                    .title_role(Role::Title)
                    .gap();
                if show_header {
                    dialog = dialog.text(header.clone(), Role::Base).gap();
                }
                for (index, label) in visible {
                    dialog = dialog.text(
                        label.clone(),
                        if *index == selection {
                            Role::Selected
                        } else {
                            Role::Base
                        },
                    );
                }
                if let Some((status, role)) = status {
                    dialog = dialog.status(status.clone(), *role);
                }
                if selection_blocked {
                    dialog = dialog.notice(
                        "Resize to review the selected agent before granting control.",
                        Role::Warning,
                    );
                }
                dialog
            };
        let indexed: Vec<(usize, String)> = labels.iter().cloned().enumerate().collect();
        let full = make(true, &indexed, &status);
        let full_layout = full.layout(size);
        let header_rows = u16::try_from(wrap_cells(&header, width).count())
            .unwrap_or(u16::MAX)
            .saturating_add(if full_layout.compact() { 0 } else { 2 });
        let capacity = usize::from(full_layout.body().height.saturating_sub(header_rows));
        let selected = selection.min(indexed.len().saturating_sub(1));
        let row_counts: Vec<u16> = indexed
            .iter()
            .map(|(_, label)| {
                u16::try_from(wrap_cells(label, width).count().max(1)).unwrap_or(u16::MAX)
            })
            .collect();
        let (first, last, show_header) = if indexed.is_empty() {
            (0, 0, true)
        } else if capacity == 0 || usize::from(row_counts[selected]) > capacity {
            (
                selected,
                selected + 1,
                capacity > 0 && row_counts[selected] <= capacity as u16,
            )
        } else {
            let mut first = selected;
            let mut last = selected + 1;
            let mut total = usize::from(row_counts[selected]);
            while first > 0 && total + usize::from(row_counts[first - 1]) <= capacity {
                first -= 1;
                total += usize::from(row_counts[first]);
            }
            while last < indexed.len() && total + usize::from(row_counts[last]) <= capacity {
                total += usize::from(row_counts[last]);
                last += 1;
            }
            (first, last, true)
        };
        let visible = if first < last {
            &indexed[first..last]
        } else {
            &[]
        };
        let dialog = make(show_header, visible, &status);
        let layout = dialog.layout(size);
        dialog.paint(surface, theme, &layout, None, place);
        return layout.complete();
    }

    let Form {
        kind,
        fields,
        error,
        pending,
        ambiguous,
        choices,
        selection,
        restore,
        target,
        ..
    } = form;
    let p = Projection {
        kind: &*kind,
        fields: &*fields,
        error: error.as_deref(),
        pending: pending.as_deref(),
        ambiguous: *ambiguous,
        selection: *selection,
        restore: restore.as_deref(),
        target: target.as_ref(),
        registry,
    };
    let mut dialog = build(&p);
    let mut layout = dialog.layout(size);
    if selection_blocked && matches!(p.kind, FormKind::ReopenPane { .. }) {
        dialog = dialog.notice(
            "Resize to review the selected launch directory.",
            Role::Warning,
        );
        layout = dialog.layout(size);
    }
    let warning_incomplete = p.fields.warning.is_some() && !layout.complete();
    if warning_incomplete {
        dialog = p.fields.warning_resize_dialog(
            title(p.kind),
            p.kind.has_directory(),
            p.error,
            p.pending_active(),
        );
        layout = dialog.layout(size);
    }
    if matches!(p.kind, FormKind::ConfirmClipboardPaths(_))
        && !layout.complete()
        && p.error.is_none()
        && p.pending.is_none()
    {
        dialog = dialog.status(
            "Make the terminal larger to review all paths",
            Role::Warning,
        );
        layout = dialog.layout(size);
    }
    let choices_state = has_choices.then_some((&mut *choices, enabled));
    dialog.paint(surface, theme, &layout, choices_state, place);
    layout.complete() && !warning_incomplete
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::display::{DisplayAgent, DisplayControl, DisplayController, DisplayTarget};

    fn size() -> Size {
        Size {
            cols: 84,
            rows: 24,
            cell_width: 9,
            cell_height: 18,
        }
    }

    fn registry() -> RegistrySnapshot {
        RegistrySnapshot {
            revision: 1,
            workspaces: vec![Workspace {
                id: "w1".into(),
                name: "Main".into(),
                revision: 1,
                windows: Vec::new(),
            }],
            panes: Vec::new(),
            graphical_panes: Vec::new(),
            chat_panes: Vec::new(),
        }
    }

    fn painted(surface: &UiSurface) -> String {
        surface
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
            .join("\n")
    }

    #[test]
    fn content_fit_sizes_fields_and_confirmations_from_actual_content() {
        let registry = registry();
        let max = size();
        let mut create = Form::new(FormKind::CreateWorkspace, "workspace".into(), None);
        create.fields.inherit_directory(PathBuf::from("/tmp/work"));
        create.fields.focus_directory_for_creation();
        let content = preferred_size(&create, &registry, max);
        assert!(content.cols < 60, "{content:?}");
        assert!(content.rows < 14, "{content:?}");
        let layout = create
            .fields
            .dialog("Create workspace", true, None, false)
            .layout(content);
        assert!(layout.complete(), "{layout:?}");

        let rename = Form::new(FormKind::RenameWorkspace, "name".into(), None);
        let compact = preferred_size(&rename, &registry, max);
        assert!(compact.cols < 40, "{compact:?}");
        assert!(compact.rows < 10, "{compact:?}");

        let mut close = Form::new(FormKind::CloseWorkspace, String::new(), None);
        close.target = Some((SidebarTarget::Workspace("w1".into()), 1));
        let confirmation = preferred_size(&close, &registry, max);
        assert!(confirmation.cols < 70, "{confirmation:?}");
        assert!(confirmation.rows < 10, "{confirmation:?}");
    }

    #[test]
    fn fields_paint_with_shared_faces_and_plain_fallback() {
        let registry = registry();
        let mut form = Form::new(FormKind::CreateWorkspace, String::new(), None);
        form.fields.inherit_directory(PathBuf::from("/work"));
        form.fields.focus_directory_for_creation();
        let content = preferred_size(&form, &registry, size());

        let mut surface = UiSurface::new(content);
        let mut faces = Vec::new();
        let mut place = |_: &mut Frame, _: Rect, face: Face| {
            faces.push(face);
            true
        };
        assert!(paint(
            &mut surface,
            &Theme::default(),
            content,
            &mut form,
            &registry,
            false,
            &mut place,
        ));
        assert!(faces.contains(&Face::Field { focused: true }));
        assert!(faces.contains(&Face::Field { focused: false }));
        let text = painted(&surface);
        assert!(text.contains("Name (blank chooses automatically)"));
        assert!(text.contains("Working directory"));
        assert!(!text.contains('['), "{text}");
        assert!(surface.frame.cursor.visible);

        let mut plain = UiSurface::new(content);
        let mut no_face = |_: &mut Frame, _: Rect, _: Face| false;
        assert!(paint(
            &mut plain,
            &Theme::default(),
            content,
            &mut form,
            &registry,
            false,
            &mut no_face,
        ));
        let text = painted(&plain);
        assert!(text.contains('['), "{text}");
        assert!(text.contains(']'), "{text}");
    }

    #[test]
    fn confirmation_uses_shared_choice_row_and_content_fit_pointer_geometry() {
        let registry = registry();
        let mut form = Form::new(FormKind::CloseWorkspace, String::new(), None);
        form.target = Some((SidebarTarget::Workspace("w1".into()), 1));
        let content = preferred_size(&form, &registry, size());
        let mut surface = UiSurface::new(content);
        let mut faces = Vec::new();
        let mut place = |_: &mut Frame, _: Rect, face: Face| {
            faces.push(face);
            false
        };
        assert!(paint(
            &mut surface,
            &Theme::default(),
            content,
            &mut form,
            &registry,
            false,
            &mut place,
        ));
        assert!(faces.iter().any(|face| matches!(face, Face::Choice { .. })));
        let text = painted(&surface);
        assert!(text.contains("Main"), "{text}");
        assert!(text.contains("Cancel"), "{text}");
        assert!(text.contains("Close"), "{text}");
        let (y, row) = surface
            .frame
            .rows
            .iter()
            .enumerate()
            .find_map(|(y, row)| {
                let label: String = row.cells.iter().map(|cell| cell.text.as_str()).collect();
                label.contains("[Close]").then_some((y as u16, label))
            })
            .expect("painted choice row");
        let x = row.find("Close").unwrap() as u16 + 1;
        let enabled = choices_enabled(&form, content, false, &registry);
        assert_eq!(
            form.choices
                .pointer(Some((x, y)), MouseButton::Left, MouseAction::Press, enabled,),
            None
        );
        assert_eq!(
            form.choices.pointer(
                Some((x, y)),
                MouseButton::Left,
                MouseAction::Release,
                enabled,
            ),
            Some(bkpr_tui_framework::button::Choice::Affirm)
        );
        let clipped = Size {
            cols: 20,
            rows: 3,
            ..size()
        };
        assert!(!choices_enabled(&form, clipped, false, &registry)[1]);
    }

    #[test]
    fn clipboard_confirmation_requires_every_wrapped_path_visible() {
        let paths: Vec<(PathBuf, String)> =
            vec![(PathBuf::from("/tmp/long path/file.txt"), "file.txt".into())];
        assert!(clipboard_paths_visible(
            Size {
                cols: 56,
                rows: 12,
                ..size()
            },
            &paths
        ));
        assert!(!clipboard_paths_visible(
            Size {
                cols: 20,
                rows: 5,
                ..size()
            },
            &paths
        ));
        let form = Form::new(
            FormKind::ConfirmClipboardPaths(paths.into()),
            String::new(),
            None,
        );
        let registry = registry();
        assert_eq!(
            choices_enabled(
                &form,
                Size {
                    cols: 56,
                    rows: 12,
                    ..size()
                },
                false,
                &registry,
            ),
            [true, true]
        );
        assert_eq!(
            choices_enabled(
                &form,
                Size {
                    cols: 20,
                    rows: 5,
                    ..size()
                },
                false,
                &registry,
            ),
            [true, false]
        );
    }

    #[test]
    fn chooser_forms_use_shared_rows_and_preserve_selection_markers() {
        let registry = registry();
        let target = DisplayTarget {
            session_instance_id: "session".into(),
            pane_id: "pane".into(),
            source_id: "source".into(),
            source_generation: 1,
        };
        let control = DisplayControl {
            revision: 1,
            holder: Some(DisplayController::Agent {
                agent: DisplayAgent {
                    launch_id: "agent-one".into(),
                    binding_generation: 1,
                },
            }),
            geometry: None,
        };
        let agents = vec![
            (
                "Agent one".into(),
                DisplayAgent {
                    launch_id: "agent-one".into(),
                    binding_generation: 1,
                },
            ),
            (
                "Agent two".into(),
                DisplayAgent {
                    launch_id: "agent-two".into(),
                    binding_generation: 2,
                },
            ),
        ];
        let mut form = Form::new(
            FormKind::DisplayControl {
                target,
                control,
                agents,
            },
            String::new(),
            None,
        );
        form.selection = 1;
        let content = preferred_size(&form, &registry, size());
        assert!(content.cols < 60, "{content:?}");
        assert_eq!(selection_count(&form, content, &registry), 2);
        assert!(page_rows(&form, content, &registry) >= 1);
        let mut surface = UiSurface::new(content);
        let mut no_face = |_: &mut Frame, _: Rect, _: Face| false;
        assert!(paint(
            &mut surface,
            &Theme::default(),
            content,
            &mut form,
            &registry,
            false,
            &mut no_face,
        ));
        let text = painted(&surface);
        assert!(text.contains("Current controller: agent-one"), "{text}");
        assert!(text.contains("▸ Agent two"), "{text}");

        let mut reopen = Form::new(
            FormKind::ReopenPane {
                workspace_id: "w1".into(),
                window_id: "win".into(),
                expected_revision: 1,
                pane_id: "pane".into(),
                selection_epoch: 0,
                cwd: PathBuf::from("/old/cwd"),
            },
            String::new(),
            None,
        );
        reopen.selection = 1;
        let content = preferred_size(&reopen, &registry, size());
        let mut surface = UiSurface::new(content);
        assert!(paint(
            &mut surface,
            &Theme::default(),
            content,
            &mut reopen,
            &registry,
            false,
            &mut no_face,
        ));
        let text = painted(&surface);
        assert!(text.contains("/old/cwd"), "{text}");
        assert!(text.contains("▸ Default launch directory"), "{text}");
        assert_eq!(selection_count(&reopen, content, &registry), 2);
    }

    fn pane(project: Option<bkpr_protocol::ProjectSnapshot>) -> bkpr_protocol::PaneInfo {
        bkpr_protocol::PaneInfo {
            id: "p".into(),
            workspace_id: None,
            window_id: None,
            title: "pane".into(),
            status: bkpr_protocol::PaneStatus::Running,
            exit_code: None,
            cwd: PathBuf::from("/tmp"),
            foreground_cwd: None,
            harness: None,
            harness_status: None,
            harness_status_changed_at_ms: None,
            project,
            home: PathBuf::from("/tmp"),
            isolated_environment: false,
        }
    }

    #[test]
    fn display_control_keeps_selected_wrapped_recipient_visible() {
        let registry = registry();
        let target = DisplayTarget {
            session_instance_id: "session".into(),
            pane_id: "pane".into(),
            source_id: "source".into(),
            source_generation: 1,
        };
        let agents: Vec<(String, DisplayAgent)> = (1..=6)
            .map(|index| {
                (
                    format!("Agent {index} with a long wrapped descriptor for scrolling"),
                    DisplayAgent {
                        launch_id: format!("agent-{index}"),
                        binding_generation: index,
                    },
                )
            })
            .collect();
        let mut form = Form::new(
            FormKind::DisplayControl {
                target,
                control: DisplayControl {
                    revision: 1,
                    holder: None,
                    geometry: None,
                },
                agents,
            },
            String::new(),
            None,
        );
        form.selection = 5;
        let content = Size {
            cols: 42,
            rows: 8,
            ..size()
        };
        let mut surface = UiSurface::new(content);
        let mut no_face = |_: &mut Frame, _: Rect, _: Face| false;
        paint(
            &mut surface,
            &Theme::default(),
            content,
            &mut form,
            &registry,
            false,
            &mut no_face,
        );
        let text = painted(&surface);
        assert!(text.contains("▸ Agent 6"), "{text}");
        assert!(page_rows(&form, content, &registry) >= 1);
    }

    #[test]
    fn project_pages_do_not_skip_lines_and_metadata_absence_is_distinct() {
        let cwd = format!("/tmp/{}", "segment-".repeat(12));
        let snapshot = bkpr_protocol::ProjectSnapshot {
            cwd: PathBuf::from(cwd),
            state: bkpr_protocol::ProjectState::NotRepository,
            repository: None,
            ci: None,
            error: None,
        };
        let mut registry = registry();
        registry.panes.push(pane(Some(snapshot)));
        let mut form = Form::new(FormKind::ProjectDetails, String::new(), Some("p".into()));
        let content = Size {
            cols: 24,
            rows: 8,
            ..size()
        };
        let width = dialog::body_width(content.cols);
        let p = projection(&form, &registry);
        let lines: Vec<String> = raw_project_details(&p)
            .iter()
            .flat_map(|line| wrap_cells(line, width))
            .collect();
        let page = page_rows(&form, content, &registry);
        assert!(page > 1);
        assert!(lines.len() > page, "{lines:?}");
        let render = |form: &mut Form| {
            let mut surface = UiSurface::new(content);
            let mut no_face = |_: &mut Frame, _: Rect, _: Face| false;
            paint(
                &mut surface,
                &Theme::default(),
                content,
                form,
                &registry,
                false,
                &mut no_face,
            );
            painted(&surface)
        };
        form.selection = 0;
        let first = render(&mut form);
        assert!(first.contains(lines[0].as_str()), "{first}");
        assert!(!first.contains(lines[page].as_str()), "{first}");
        form.selection = page;
        let second = render(&mut form);
        assert!(second.contains(lines[page].as_str()), "{second}");

        let mut awaiting = registry.clone();
        awaiting.panes = vec![pane(None)];
        let awaiting_form = Form::new(FormKind::ProjectDetails, String::new(), Some("p".into()));
        let mut surface = UiSurface::new(content);
        let mut no_face = |_: &mut Frame, _: Rect, _: Face| false;
        paint(
            &mut surface,
            &Theme::default(),
            content,
            &mut { awaiting_form },
            &awaiting,
            false,
            &mut no_face,
        );
        let text: String = painted(&surface).split_whitespace().collect();
        assert!(text.contains("awaitingforegrounddirectory"), "{text}");
        assert!(!text.contains("Focusedpaneisunavailable"), "{text}");

        let missing = Form::new(
            FormKind::ProjectDetails,
            String::new(),
            Some("absent".into()),
        );
        let mut surface = UiSurface::new(content);
        let mut no_face = |_: &mut Frame, _: Rect, _: Face| false;
        paint(
            &mut surface,
            &Theme::default(),
            content,
            &mut { missing },
            &awaiting,
            false,
            &mut no_face,
        );
        let text: String = painted(&surface).split_whitespace().collect();
        assert!(text.contains("Focusedpaneisunavailable"), "{text}");
    }

    #[test]
    fn clipped_external_display_warning_shows_resize_instruction() {
        let registry = registry();
        let mut form = Form::new(
            FormKind::CreateDisplay {
                placement: GraphicalPlacement {
                    session_instance_id: "session".into(),
                    workspace_id: "w1".into(),
                    window_id: "window".into(),
                    expected_revision: 1,
                    new_window: false,
                    split: None,
                },
                managed: false,
            },
            String::new(),
            None,
        );
        form.fields.primary_label = Some("Absolute RFB Unix socket on owning host");
        form.fields.warning = Some(&[
            "Observation only.",
            "Enable shared viewing on the RFB server.",
            "If it ignores Bkpr's shared-view request,",
            "attaching may disconnect existing viewers.",
        ]);
        let full = preferred_size(&form, &registry, size());
        let mut surface = UiSurface::new(full);
        let mut no_face = |_: &mut Frame, _: Rect, _: Face| false;
        assert!(paint(
            &mut surface,
            &Theme::default(),
            full,
            &mut form,
            &registry,
            false,
            &mut no_face,
        ));
        assert!(painted(&surface).contains("attaching may disconnect existing viewers."));

        let small = Size {
            cols: 36,
            rows: 6,
            ..size()
        };
        let mut surface = UiSurface::new(small);
        let complete = paint(
            &mut surface,
            &Theme::default(),
            small,
            &mut form,
            &registry,
            false,
            &mut no_face,
        );
        assert!(!complete);
        let text: String = painted(&surface).split_whitespace().collect();
        assert!(
            text.contains("Resizetoreadthewarningbeforeattaching."),
            "{}",
            painted(&surface)
        );

        form.pending = Some("Submitting; waiting for backend receipt".into());
        let mut pending_surface = UiSurface::new(small);
        paint(
            &mut pending_surface,
            &Theme::default(),
            small,
            &mut form,
            &registry,
            false,
            &mut no_face,
        );
        let pending_text: String = painted(&pending_surface).split_whitespace().collect();
        assert!(
            pending_text.contains("Resizetoreadthewarningbeforeattaching."),
            "{}",
            painted(&pending_surface)
        );
        assert!(
            pending_text.contains("Submitting;waitingforbackendreceipt"),
            "{}",
            painted(&pending_surface)
        );
    }

    #[test]
    fn chooser_selection_must_be_fully_reviewable_and_stays_visible_when_clipped() {
        let registry = registry();
        let target = DisplayTarget {
            session_instance_id: "session".into(),
            pane_id: "pane".into(),
            source_id: "source".into(),
            source_generation: 1,
        };
        let control = DisplayControl {
            revision: 1,
            holder: None,
            geometry: None,
        };
        let long_label = format!("Long agent {}", "name-".repeat(30));
        let agent = DisplayAgent {
            launch_id: "agent".into(),
            binding_generation: 1,
        };
        let form = Form::new(
            FormKind::DisplayControl {
                target,
                control,
                agents: vec![(long_label, agent)],
            },
            String::new(),
            None,
        );
        let normal = preferred_size(&form, &registry, size());
        assert!(selection_reviewable(&form, normal, &registry));
        let tiny = Size {
            cols: 24,
            rows: 5,
            ..size()
        };
        assert!(!selection_reviewable(&form, tiny, &registry));

        let long_cwd = PathBuf::from(format!("/very/long/{}", "segment/".repeat(12)));
        let mut reopen = Form::new(
            FormKind::ReopenPane {
                workspace_id: "w1".into(),
                window_id: "win".into(),
                expected_revision: 1,
                pane_id: "pane".into(),
                selection_epoch: 0,
                cwd: long_cwd,
            },
            String::new(),
            None,
        );
        let small = Size {
            cols: 24,
            rows: 6,
            ..size()
        };
        assert!(!selection_reviewable(&reopen, small, &registry));
        let mut surface = UiSurface::new(small);
        let mut no_face = |_: &mut Frame, _: Rect, _: Face| false;
        assert!(!paint(
            &mut surface,
            &Theme::default(),
            small,
            &mut reopen,
            &registry,
            false,
            &mut no_face,
        ));
        let text = painted(&surface);
        assert!(text.contains("/very/long"), "{text}");
        let compact: String = text.split_whitespace().collect();
        assert!(compact.contains("Resizetoreview"), "{text}");
    }
}
