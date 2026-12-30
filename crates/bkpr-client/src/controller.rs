use crate::tiling;
use crate::{metadata::ProjectSpan, project_colors::ProjectPalette};
use bkpr_protocol::*;
use bkpr_tui_framework::button::{ChoiceLabels, ChoiceRow};
use bkpr_tui_framework::tree_guides::{Focus, Prefix};
use bkpr_tui_framework::{BackgroundSpan, ForegroundSpan, Rect, Role, RoleSpan, Theme, UiSurface};
use std::collections::HashMap;
use std::fmt::Write as _;
#[path = "sidebar.rs"]
mod sidebar;
pub use sidebar::{Row as SidebarRow, RowKind as SidebarRowKind, Sidebar, SidebarTarget};

/// Exact attachment and admitted runtime selected for one session stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionStopTarget {
    /// Client-local attachment slot and connection generation.
    pub(crate) owner: crate::tree::Owner,
    /// Immutable identity captured from the original registered connection.
    pub(crate) session: SessionInfo,
    /// Literal SSH destination, absent for a local session.
    pub(crate) host: Option<String>,
}
impl SessionStopTarget {
    /// Correlates the single stop attempt with its captured attachment generation.
    pub(crate) fn key(&self) -> String {
        format!("session-stop:{}:{}", self.owner.slot, self.owner.generation)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormKind {
    CreateWorkspace,
    CreateWindow,
    /// Add a graphical leaf at the exact captured window revision.
    CreateDisplay {
        placement: bkpr_protocol::GraphicalPlacement,
        managed: bool,
    },
    /// Remove an external registration or stop the managed graphical app.
    CloseDisplay {
        pane: String,
    },
    /// Select one exact live binding for a control grant.
    DisplayControl {
        target: bkpr_protocol::display::DisplayTarget,
        control: bkpr_protocol::display::DisplayControl,
        agents: Vec<(String, bkpr_protocol::display::DisplayAgent)>,
    },
    RenameWorkspace,
    RenameWindow,
    RenamePane,
    TerminatePane,
    ReopenPane {
        workspace_id: String,
        window_id: String,
        expected_revision: u64,
        pane_id: String,
        selection_epoch: u64,
        cwd: std::path::PathBuf,
    },
    CloseWorkspace,
    CloseWindow,
    /// Stop the exact session runtime while retaining its recovery metadata.
    StopSession(SessionStopTarget),
    /// Ask whether the exact clipboard paths should be resolved on this client host.
    ConfirmClipboardPaths(std::sync::Arc<[(std::path::PathBuf, String)]>),
    ProjectDetails,
}

impl FormKind {
    pub(crate) fn has_directory(&self) -> bool {
        matches!(
            self,
            Self::CreateWorkspace | Self::CreateWindow | Self::CreateDisplay { managed: true, .. }
        )
    }

    pub(crate) fn choices(&self) -> Option<ChoiceLabels> {
        let affirm = match self {
            Self::TerminatePane
            | Self::CloseDisplay { .. }
            | Self::CloseWindow
            | Self::CloseWorkspace => "Close",
            Self::StopSession(_) => "Stop session",
            Self::ConfirmClipboardPaths(_) => "Attach",
            _ => return None,
        };
        Some(ChoiceLabels {
            cancel: "Cancel",
            affirm,
        })
    }
}

#[derive(Clone, Debug)]
pub struct Form {
    pub kind: FormKind,
    pub fields: crate::form_fields::FormFields,
    pub error: Option<String>,
    pub pending: Option<String>,
    pub ambiguous: bool,
    pub confirmed: bool,
    pub(crate) choices: ChoiceRow,
    pub selection: usize,
    pub restore: Option<String>,
    pub target: Option<(SidebarTarget, u64)>,
}
impl Form {
    pub fn new(kind: FormKind, value: String, restore: Option<String>) -> Self {
        Self {
            kind,
            fields: crate::form_fields::FormFields::new(value, std::path::PathBuf::new()),
            error: None,
            pending: None,
            ambiguous: false,
            confirmed: false,
            choices: ChoiceRow::default(),
            selection: 0,
            restore,
            target: None,
        }
    }
    /// Coordinator-owned stops continue after their presentation is dismissed.
    pub(crate) fn can_dismiss(&self) -> bool {
        matches!(self.kind, FormKind::StopSession(_)) || (self.pending.is_none() && !self.ambiguous)
    }

    pub(crate) fn can_affirm(&self, read_only: bool) -> bool {
        !read_only
            && self.pending.is_none()
            && !self.ambiguous
            && (!matches!(self.kind, FormKind::StopSession(_)) || self.error.is_none())
    }

    pub fn context(&self) -> crate::keyguide::Context {
        use crate::keyguide::Context;
        match self.kind {
            FormKind::CreateWorkspace | FormKind::CreateWindow => Context::Create,
            FormKind::CreateDisplay { managed: true, .. } => Context::Create,
            FormKind::CreateDisplay { managed: false, .. } => Context::Edit,
            FormKind::DisplayControl { .. } => Context::Chooser,
            FormKind::RenameWorkspace | FormKind::RenameWindow | FormKind::RenamePane => {
                Context::Edit
            }
            FormKind::TerminatePane
            | FormKind::CloseDisplay { .. }
            | FormKind::CloseWorkspace
            | FormKind::CloseWindow
            | FormKind::StopSession(_)
            | FormKind::ConfirmClipboardPaths(_) => Context::Confirmation,
            FormKind::ProjectDetails => Context::Details,
            FormKind::ReopenPane { .. } => Context::Chooser,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionStatus {
    Queued,
    Connecting,
    Reconnecting,
    Activating,
    Online,
    Offline,
    Rejected,
}
impl SessionStatus {
    pub(crate) fn busy(self) -> bool {
        matches!(
            self,
            Self::Connecting | Self::Reconnecting | Self::Activating
        )
    }
    pub(crate) fn badge(self) -> &'static str {
        match self {
            Self::Queued => "\u{f0150}",
            Self::Connecting | Self::Reconnecting | Self::Activating => "\u{f0a9e}",
            Self::Online => "",
            Self::Offline => "\u{f0c5f}",
            Self::Rejected => "\u{f05d6}",
        }
    }
    pub(crate) fn role(self) -> Role {
        match self {
            Self::Connecting | Self::Reconnecting | Self::Activating => Role::Warning,
            Self::Online => Role::Title,
            Self::Offline | Self::Rejected => Role::Error,
            Self::Queued => Role::Muted,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionGroup {
    pub name: String,
    pub host: Option<String>,
    pub status: SessionStatus,
    pub detail: String,
}

impl SessionGroup {
    pub(crate) fn tail_role(&self) -> Role {
        match self.status {
            SessionStatus::Online | SessionStatus::Queued => Role::Muted,
            status => status.role(),
        }
    }

    fn tail_icon(&self, spinner: char) -> Option<char> {
        if self.status.busy()
            && spinner != ' '
            && unicode_width::UnicodeWidthChar::width(spinner) == Some(1)
        {
            return Some(spinner);
        }
        match (self.host.is_some(), self.status) {
            (true, SessionStatus::Online) => Some('\u{f048d}'),
            (true, SessionStatus::Offline | SessionStatus::Rejected) => Some('\u{f048e}'),
            _ => self.status.badge().chars().next(),
        }
    }
}

#[derive(Default)]
struct SidebarCaptionPart<'a> {
    text: &'a str,
    width: u16,
    ellipsis: bool,
}
impl<'a> SidebarCaptionPart<'a> {
    fn fit(text: &'a str, width: u16) -> Self {
        use unicode_segmentation::UnicodeSegmentation as _;
        if width == 0 {
            return Self::default();
        }
        let mut columns = 0;
        let mut ellipsis_end = 0;
        let mut ellipsis_columns = 0;
        for (offset, glyph) in text.grapheme_indices(true) {
            let advance = unicode_width::UnicodeWidthStr::width(glyph);
            if columns + advance > usize::from(width) {
                return Self {
                    text: &text[..ellipsis_end],
                    width: ellipsis_columns + 1,
                    ellipsis: true,
                };
            }
            columns += advance;
            if columns < usize::from(width) {
                ellipsis_end = offset + glyph.len();
                ellipsis_columns = columns as u16;
            }
        }
        Self {
            text,
            width: columns as u16,
            ellipsis: false,
        }
    }

    fn push_to(&self, caption: &mut String) {
        caption.push_str(self.text);
        if self.ellipsis {
            caption.push('…');
        }
    }
}

struct SessionCaptionLayout<'a> {
    name: SidebarCaptionPart<'a>,
    host: SidebarCaptionPart<'a>,
    tail_width: u16,
}
fn session_caption_layout(group: &SessionGroup, width: u16) -> SessionCaptionLayout<'_> {
    let body = width.saturating_sub(2);
    let mut layout = SessionCaptionLayout {
        name: SidebarCaptionPart::default(),
        host: SidebarCaptionPart::default(),
        tail_width: 0,
    };
    if body >= 3 && group.tail_icon(' ').is_some() {
        layout.tail_width = 1;
        if let Some(host) = group.host.as_deref().filter(|host| !host.is_empty())
            && body >= 5
        {
            // Keep at least half the usable text space for the name, but let a
            // short name release its unused share to the right-aligned host.
            let name_share = SidebarCaptionPart::fit(&group.name, (body - 3).div_ceil(2));
            layout.host = SidebarCaptionPart::fit(host, body - 3 - name_share.width);
            layout.tail_width += 1 + layout.host.width;
        }
    }
    let name_width = body.saturating_sub(layout.tail_width + u16::from(layout.tail_width > 0));
    layout.name = SidebarCaptionPart::fit(&group.name, name_width);
    layout
}

/// Width of the right-aligned host/status slot, excluding the preceding gap.
/// This shares caption layout without formatting or allocating a second string.
fn session_tail_width(group: &SessionGroup, width: u16) -> u16 {
    session_caption_layout(group, width).tail_width
}

/// The beekeeper and its spacer stay fixed. The name gets a fair share before
/// the optional host, whose status icon is replaced rather than supplemented.
fn session_caption(group: &SessionGroup, spinner: char, width: u16) -> String {
    if width == 0 {
        return String::new();
    }
    let layout = session_caption_layout(group, width);
    let mut caption = String::with_capacity(usize::from(width) * 4);
    caption.push('\u{f14e2}');
    if width == 1 {
        return caption;
    }
    caption.push(' ');
    layout.name.push_to(&mut caption);
    caption.extend(std::iter::repeat_n(
        ' ',
        usize::from(width - 2 - layout.name.width - layout.tail_width),
    ));
    if layout.tail_width > 0 {
        caption.push(group.tail_icon(spinner).expect("layout reserves an icon"));
        if layout.tail_width > 1 {
            caption.push(' ');
            layout.host.push_to(&mut caption);
        }
    }
    caption
}

/// View-local IDs to reconcile against the registry of a newly admitted attachment.
pub(super) struct DisplayedWindow {
    workspace: String,
    window: String,
    focused: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Zoom {
    workspace: String,
    window: String,
    pane: String,
    layout: LayoutNode,
}

pub struct Controller {
    pub workspace: Option<String>,
    pub window: Option<String>,
    pub focused: Option<String>,
    remembered: HashMap<String, String>,
    remembered_windows: HashMap<String, String>,
    pub prefix: bool,
    pub form: Option<Form>,
    pub suppressed: std::collections::HashSet<String>,
    pub sidebar: Sidebar,
    /// Provenance of this controller's owner; never used to route another group.
    pub remote: Option<(String, String)>,
    pub(crate) session_spinner: char,
    zoom: Option<Zoom>,
}
impl Controller {
    pub fn new(registry: &RegistrySnapshot) -> Self {
        Self::with_displayed_window(registry, None)
    }

    /// Initialize selection and navigation from the same authoritative snapshot.
    pub(super) fn with_displayed_window(
        registry: &RegistrySnapshot,
        displayed: Option<DisplayedWindow>,
    ) -> Self {
        let (workspace, window, focused) = displayed.map_or((None, None, None), |selection| {
            (
                Some(selection.workspace),
                Some(selection.window),
                selection.focused,
            )
        });
        let mut state = Self {
            workspace,
            window,
            focused,
            remembered: HashMap::new(),
            remembered_windows: HashMap::new(),
            prefix: false,
            form: None,
            suppressed: Default::default(),
            sidebar: Sidebar::default(),
            remote: None,
            session_spinner: ' ',
            zoom: None,
        };
        state.reconcile(registry);
        state
    }

    /// Capture navigation IDs without retaining a view, input state or authority.
    pub(super) fn displayed_window(&self) -> Option<DisplayedWindow> {
        let workspace = self.workspace.as_ref()?;
        let window = self.window.as_ref()?;
        Some(DisplayedWindow {
            workspace: workspace.clone(),
            window: window.clone(),
            focused: self.focused.clone(),
        })
    }
    pub(crate) fn sidebar_rows(&self, size: Size, guide_rows: u16) -> usize {
        let sidebar = screen_geometry(size, self.sidebar.preferred_columns).0;
        sidebar_content_rows(sidebar, guide_rows)
    }

    pub fn current<'a>(&self, registry: &'a RegistrySnapshot) -> Option<&'a Workspace> {
        registry
            .workspaces
            .iter()
            .find(|w| Some(&w.id) == self.workspace.as_ref())
    }
    pub fn current_window<'a>(&self, registry: &'a RegistrySnapshot) -> Option<&'a Window> {
        self.current(registry)?
            .windows
            .iter()
            .find(|window| Some(&window.id) == self.window.as_ref())
    }
    pub fn reconcile(&mut self, registry: &RegistrySnapshot) {
        self.remembered_windows.retain(|workspace, window| {
            registry.workspaces.iter().any(|w| {
                &w.id == workspace && w.windows.iter().any(|candidate| &candidate.id == window)
            })
        });
        self.remembered.retain(|window, pane| {
            registry
                .workspaces
                .iter()
                .flat_map(|w| &w.windows)
                .any(|w| &w.id == window && contains_leaf(w.layout.as_ref(), pane))
        });
        if self.current(registry).is_none() {
            self.workspace = initial_workspace(registry).map(|w| w.id.clone());
            self.window = None;
            self.focused = None;
        }
        if self.current_window(registry).is_none() {
            self.window = self.current(registry).and_then(|workspace| {
                self.remembered_windows
                    .get(&workspace.id)
                    .and_then(|id| workspace.windows.iter().find(|window| &window.id == id))
                    .or_else(|| initial_window(workspace, registry))
                    .map(|window| window.id.clone())
            });
            self.focused = None;
        }
        let mut ids = Vec::new();
        if let Some(window) = self.current_window(registry) {
            leaves(window.layout.as_ref(), &mut ids);
        }
        if !self.focused.as_ref().is_some_and(|id| ids.contains(id)) {
            self.focused =
                self.window
                    .as_ref()
                    .and_then(|window| self.remembered.get(window))
                    .filter(|id| ids.contains(id))
                    .cloned()
                    .or_else(|| {
                        ids.iter()
                            .find(|id| {
                                registry.panes.iter().any(|pane| {
                                    pane.id == **id && pane.status == PaneStatus::Running
                                })
                            })
                            .cloned()
                    })
                    .or_else(|| ids.first().cloned());
        }
        if let (Some(workspace), Some(window)) = (&self.workspace, &self.window) {
            self.remembered_windows
                .insert(workspace.clone(), window.clone());
        }
        if let (Some(window), Some(pane)) = (&self.window, &self.focused) {
            self.remembered.insert(window.clone(), pane.clone());
        }
        let keep_zoom = self.zoom.as_ref().is_some_and(|zoom| {
            self.workspace.as_deref() == Some(zoom.workspace.as_str())
                && self.window.as_deref() == Some(zoom.window.as_str())
                && self.focused.as_deref() == Some(zoom.pane.as_str())
                && self
                    .current_window(registry)
                    .and_then(|window| window.layout.as_ref())
                    == Some(&zoom.layout)
        });
        if !keep_zoom {
            self.zoom = None;
        }
        self.sidebar.reconcile(
            registry,
            self.workspace.as_deref(),
            self.window.as_deref(),
            self.focused.as_deref(),
        );
    }
    pub fn focus(&mut self, pane: String) {
        if self.focused.as_deref() != Some(pane.as_str()) {
            self.zoom = None;
        }
        self.focused = Some(pane.clone());
        if let Some(window) = &self.window {
            self.remembered.insert(window.clone(), pane);
        }
    }

    /// Focused pane displayed over the whole window, if any.
    pub(crate) fn zoom_pane(&self) -> Option<&str> {
        self.zoom.as_ref().map(|zoom| zoom.pane.as_str())
    }

    /// Whether the zoomed presentation is currently active.
    pub(crate) fn zoomed(&self) -> bool {
        self.zoom.is_some()
    }

    /// Drop the local zoom presentation without changing the authoritative layout.
    pub(crate) fn clear_zoom(&mut self) {
        self.zoom = None;
    }

    /// Whether the focused pane can toggle zoom, including unzooming an active pane.
    pub(crate) fn can_toggle_zoom(&self, registry: &RegistrySnapshot) -> bool {
        if self.zoom.is_some() {
            return true;
        }
        let Some(window) = self.current_window(registry) else {
            return false;
        };
        let Some(pane) = self.focused.as_deref() else {
            return false;
        };
        zoomable_layout(window.layout.as_ref(), pane)
    }

    /// Toggle the focused pane between full-window presentation and the backend layout.
    /// Returns `false` when a single pane already fills the window.
    pub(crate) fn toggle_zoom(&mut self, registry: &RegistrySnapshot) -> bool {
        if self.zoom.take().is_some() {
            return true;
        }
        let Some(window) = self.current_window(registry) else {
            return false;
        };
        let (Some(workspace), Some(pane)) = (self.workspace.as_ref(), self.focused.as_ref()) else {
            return false;
        };
        let Some(layout) = window.layout.as_ref().filter(|layout| {
            matches!(layout, LayoutNode::Split { .. }) && contains_leaf(Some(layout), pane)
        }) else {
            return false;
        };
        self.zoom = Some(Zoom {
            workspace: workspace.clone(),
            window: window.id.clone(),
            pane: pane.clone(),
            layout: layout.clone(),
        });
        true
    }
    pub fn switch(&mut self, id: String, registry: &RegistrySnapshot) {
        if self.workspace.as_ref() != Some(&id) {
            self.workspace = Some(id);
            self.window = None;
            self.focused = None;
        }
        self.reconcile(registry);
    }
    pub fn switch_window(&mut self, id: String, registry: &RegistrySnapshot) {
        if !self
            .current(registry)
            .is_some_and(|workspace| workspace.windows.iter().any(|window| window.id == id))
        {
            return;
        }
        if self.window.as_ref() != Some(&id) {
            self.window = Some(id);
            self.focused = None;
        }
        self.reconcile(registry);
    }
    pub fn cycle_workspace(&mut self, registry: &RegistrySnapshot, delta: isize) {
        if registry.workspaces.is_empty() {
            return;
        }
        let index = registry
            .workspaces
            .iter()
            .position(|w| Some(&w.id) == self.workspace.as_ref())
            .unwrap_or(0);
        let next = (index as isize + delta).rem_euclid(registry.workspaces.len() as isize) as usize;
        self.switch(registry.workspaces[next].id.clone(), registry);
    }
    pub fn cycle_pane(&mut self, registry: &RegistrySnapshot) {
        let mut ids = Vec::new();
        if let Some(window) = self.current_window(registry) {
            leaves(window.layout.as_ref(), &mut ids);
        }
        if ids.is_empty() {
            return;
        }
        let next = self
            .focused
            .as_ref()
            .and_then(|id| ids.iter().position(|p| p == id))
            .map(|i| (i + 1) % ids.len())
            .unwrap_or(0);
        self.focus(ids[next].clone());
    }
    pub fn open(&mut self, kind: FormKind, value: String) {
        self.form = Some(Form::new(kind, value, self.focused.clone()));
    }
    pub fn cancel(&mut self) {
        if let Some(form) = self.form.take() {
            if self.focused.as_deref() != form.restore.as_deref() {
                self.zoom = None;
            }
            self.focused = form.restore;
        }
    }
}
fn initial_workspace(registry: &RegistrySnapshot) -> Option<&Workspace> {
    registry
        .workspaces
        .iter()
        .find(|workspace| {
            workspace
                .windows
                .iter()
                .any(|window| has_running_projection(window.layout.as_ref(), registry))
        })
        .or_else(|| registry.workspaces.first())
}

fn initial_window<'a>(workspace: &'a Workspace, registry: &RegistrySnapshot) -> Option<&'a Window> {
    workspace
        .windows
        .iter()
        .find(|window| has_running_projection(window.layout.as_ref(), registry))
        .or_else(|| {
            workspace
                .windows
                .iter()
                .find(|window| !matches!(window.layout, Some(LayoutNode::Chat { .. })))
        })
        .or_else(|| workspace.windows.first())
}

/// Whether this layout has another pane to hide while zooming `pane`.
pub(crate) fn zoomable_layout(layout: Option<&LayoutNode>, pane: &str) -> bool {
    layout.is_some_and(|layout| {
        matches!(layout, LayoutNode::Split { .. }) && contains_leaf(Some(layout), pane)
    })
}

pub(super) fn contains_leaf(layout: Option<&LayoutNode>, pane: &str) -> bool {
    layout.is_some_and(|layout| layout.contains(pane))
}

fn has_running_projection(layout: Option<&LayoutNode>, registry: &RegistrySnapshot) -> bool {
    match layout {
        Some(LayoutNode::Leaf { pane_id }) => registry
            .panes
            .iter()
            .any(|pane| pane.id == *pane_id && pane.status == PaneStatus::Running),
        Some(LayoutNode::Graphical { pane_id }) => registry
            .graphical_panes
            .iter()
            .any(|pane| pane.id == *pane_id),
        Some(LayoutNode::Split { first, second, .. }) => {
            has_running_projection(Some(first), registry)
                || has_running_projection(Some(second), registry)
        }
        Some(LayoutNode::Chat { .. }) | None => false,
    }
}

/// An identified pane's authoritative placement, whatever it displays.
pub(crate) struct OwnedPane<'a> {
    pub workspace: &'a str,
    pub window: &'a str,
    /// Exact leaf to place in the owning window's layout.
    pub leaf: LayoutNode,
    /// The owning window's layout already contains it.
    pub displayed: bool,
}

pub(crate) fn owned_pane<'a>(registry: &'a RegistrySnapshot, id: &str) -> Option<OwnedPane<'a>> {
    let pane_id = id.to_owned();
    let (workspace, window, leaf) =
        if let Some(pane) = registry.panes.iter().find(|pane| pane.id == id) {
            (
                pane.workspace_id.as_ref()?,
                pane.window_id.as_ref()?,
                LayoutNode::Leaf { pane_id },
            )
        } else if let Some(pane) = registry.graphical_panes.iter().find(|pane| pane.id == id) {
            (
                &pane.workspace_id,
                &pane.window_id,
                LayoutNode::Graphical { pane_id },
            )
        } else {
            let pane = registry.chat_panes.iter().find(|pane| pane.id == id)?;
            (
                &pane.workspace_id,
                &pane.window_id,
                LayoutNode::Chat { pane_id },
            )
        };
    let displayed = registry
        .workspaces
        .iter()
        .filter(|entry| entry.id == *workspace)
        .flat_map(|entry| &entry.windows)
        .any(|entry| entry.id == *window && contains_leaf(entry.layout.as_ref(), id));
    Some(OwnedPane {
        workspace,
        window,
        leaf,
        displayed,
    })
}

pub(crate) fn chat_pane<'a>(
    registry: &'a RegistrySnapshot,
    workspace: &str,
) -> Option<&'a ChatPaneInfo> {
    registry
        .chat_panes
        .iter()
        .find(|pane| pane.workspace_id == workspace)
}

pub fn leaves(layout: Option<&LayoutNode>, result: &mut Vec<String>) {
    match layout {
        Some(LayoutNode::Split { first, second, .. }) => {
            leaves(Some(first), result);
            leaves(Some(second), result);
        }
        Some(leaf) => result.extend(leaf.pane_id().map(str::to_owned)),
        None => {}
    }
}

/// Split `target` with an existing owned leaf, or place it in an empty layout.
pub(crate) fn split_leaf(
    layout: Option<LayoutNode>,
    target: &str,
    leaf: LayoutNode,
    axis: Axis,
) -> LayoutNode {
    match layout {
        Some(node) if node.pane_id() == Some(target) => LayoutNode::Split {
            axis,
            ratio: 500,
            first: Box::new(node),
            second: Box::new(leaf),
        },
        Some(LayoutNode::Split {
            axis: old,
            ratio,
            first,
            second,
        }) => {
            let (first, second) = if first.contains(target) {
                (split_leaf(Some(*first), target, leaf, axis), *second)
            } else {
                (*first, split_leaf(Some(*second), target, leaf, axis))
            };
            LayoutNode::Split {
                axis: old,
                ratio,
                first: Box::new(first),
                second: Box::new(second),
            }
        }
        Some(other) => other,
        None => leaf,
    }
}
pub fn remove_leaf(layout: Option<LayoutNode>, target: &str) -> Option<LayoutNode> {
    match layout {
        Some(node) if node.pane_id() == Some(target) => None,
        Some(LayoutNode::Split {
            axis,
            ratio,
            first,
            second,
        }) => match (
            remove_leaf(Some(*first), target),
            remove_leaf(Some(*second), target),
        ) {
            (Some(first), Some(second)) => Some(LayoutNode::Split {
                axis,
                ratio,
                first: Box::new(first),
                second: Box::new(second),
            }),
            (first, second) => first.or(second),
        },
        other => other,
    }
}
pub fn exchange_leaves(layout: &mut LayoutNode, first_id: &str, second_id: &str) {
    fn find<'a>(
        node: &'a mut LayoutNode,
        first_id: &str,
        second_id: &str,
    ) -> (Option<&'a mut LayoutNode>, Option<&'a mut LayoutNode>) {
        if node.pane_id() == Some(first_id) {
            return (Some(node), None);
        }
        if node.pane_id() == Some(second_id) {
            return (None, Some(node));
        }
        if let LayoutNode::Split { first, second, .. } = node {
            let (left_first, left_second) = find(first, first_id, second_id);
            let (right_first, right_second) = find(second, first_id, second_id);
            (left_first.or(right_first), left_second.or(right_second))
        } else {
            (None, None)
        }
    }
    if let (Some(first), Some(second)) = find(layout, first_id, second_id) {
        std::mem::swap(first, second);
    }
}

/// Horizontal partitions columns; vertical partitions rows. Every header and
/// content rectangle is derived from this single source, including hit testing.
pub fn layout_rects(layout: Option<&LayoutNode>, rect: Rect, result: &mut Vec<(String, Rect)>) {
    let rect = tiling::visible_area(rect);
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    match layout {
        Some(LayoutNode::Split {
            axis,
            ratio,
            first,
            second,
        }) => {
            if let Some((a, _, b)) = tiling::partition(rect, *axis, *ratio) {
                layout_rects(Some(first), a, result);
                layout_rects(Some(second), b, result);
            } else {
                layout_rects(Some(first), rect, result);
            }
        }
        Some(leaf) => result.extend(leaf.pane_id().map(|id| (id.to_owned(), rect))),
        None => {}
    }
}
pub fn screen_geometry(size: Size, preferred_columns: Option<u16>) -> (Rect, Rect) {
    // Main's launcher defaults to 38 cells, shrinking automatically on small
    // terminals. A dragged width instead leaves at least three native cells.
    let sidebar = if size.cols >= 24 {
        preferred_columns.map_or_else(
            || 38.min(size.cols / 2),
            |columns| columns.clamp(3, size.cols - 3),
        )
    } else {
        0
    };
    (
        Rect {
            x: 0,
            y: 0,
            width: sidebar,
            height: size.rows,
        },
        Rect {
            x: sidebar,
            y: 0,
            width: size.cols - sidebar,
            height: size.rows,
        },
    )
}
/// The same reserved perimeter is used by plain and graphics-backed chrome.
/// Tiny panes retain a header-only fallback rather than losing their last cell.
pub fn content(rect: Rect) -> Rect {
    let border = crate::appearance::PANE_BORDER;
    if rect.width > border.saturating_mul(2) && rect.height > border.saturating_mul(2) {
        Rect {
            x: rect.x.saturating_add(border),
            y: rect.y.saturating_add(border),
            width: rect.width - border * 2,
            height: rect.height - border * 2,
        }
    } else {
        Rect {
            y: rect.y.saturating_add(u16::from(rect.height > 1)),
            height: rect.height.saturating_sub(u16::from(rect.height > 1)),
            ..rect
        }
    }
}

/// Pane body inset, preserving the header-only fallback on small panes.
pub(crate) fn padded_content(rect: Rect, padding: u16) -> Rect {
    let body = content(rect);
    if body.x == rect.x {
        body
    } else {
        body.inset_horizontal(padding)
    }
}
pub(crate) fn recognized_harness<'a>(
    pane: &'a PaneInfo,
    snapshot: Option<&PaneSnapshot>,
) -> Option<&'a HarnessInfo> {
    let harness = pane.harness.as_ref()?;
    if pane.status != PaneStatus::Running {
        return None;
    }
    // Registry and pane streams arrive independently. Do not combine a launch
    // from one observation with a contradictory terminal identity from another.
    if snapshot.is_some_and(|snapshot| {
        snapshot.pane_id != pane.id
            || matches!(snapshot.lifecycle.as_str(), "exited" | "terminated")
            || snapshot.program_identity.as_ref().is_none_or(|identity| {
                identity.pid != harness.pid || identity.birth != harness.birth
            })
    }) {
        return None;
    }
    Some(harness)
}

/// Terminal status belongs to the observed foreground identity, not its title,
/// a previous launch, or another application's OSC record.
pub(crate) fn harness_status<'a>(
    pane: &'a PaneInfo,
    snapshot: Option<&PaneSnapshot>,
) -> Option<&'a ProgramStatus> {
    let harness = recognized_harness(pane, snapshot)?;
    pane.harness_status.as_ref().filter(|record| {
        let matching_app = match record.app.as_deref() {
            Some(app) => HarnessKind::from_command(app) == Some(harness.kind),
            None => record.id.is_empty(),
        };
        matching_app
            && matches!(
                record.state.as_str(),
                "idle" | "working" | "done" | "blocked" | "error"
            )
    })
}

fn pane_activity(pane: &PaneInfo, snapshot: Option<&PaneSnapshot>) -> &'static str {
    match pane.status {
        PaneStatus::Stopped => "■",
        PaneStatus::Exited => "×",
        PaneStatus::Running => {
            match harness_status(pane, snapshot).map(|status| status.state.as_str()) {
                Some("idle") => "\u{f03e6}",
                Some("working") => "\u{f0150}",
                Some("done") => "\u{f058}",
                Some("blocked") => "\u{f059}",
                Some("error") => "\u{f06a}",
                _ => "",
            }
        }
    }
}

fn sidebar_pane_label(
    pane: &PaneInfo,
    snapshot: Option<&PaneSnapshot>,
    width: usize,
) -> (String, std::ops::Range<u16>) {
    let status = bkpr_tui_framework::window::fit(pane_activity(pane, snapshot), width as u16);
    let suffix_width = unicode_width::UnicodeWidthStr::width(status.as_str());
    let icon = recognized_harness(pane, snapshot)
        .map(|harness| crate::branding::harness(harness.kind).glyph);
    // Main keeps the whole logo and its trailing spacer, or omits both. Never
    // let a narrow row display a clipped logo without its wide-glyph clearance.
    let prefix = icon
        .filter(|icon| {
            unicode_width::UnicodeWidthStr::width(*icon) < width.saturating_sub(suffix_width)
        })
        .map(|icon| format!("{icon} "))
        .unwrap_or_default();
    let reserved = unicode_width::UnicodeWidthStr::width(prefix.as_str()) + suffix_width;
    let name = SidebarCaptionPart::fit(
        crate::metadata::pane_title(pane, snapshot),
        width.saturating_sub(reserved) as u16,
    );
    let title_start = unicode_width::UnicodeWidthStr::width(prefix.as_str());
    let padding = width.saturating_sub(reserved + usize::from(name.width));
    let mut label = String::with_capacity(width * 4);
    label.push_str(&prefix);
    name.push_to(&mut label);
    label.extend(std::iter::repeat_n(' ', padding));
    label.push_str(&status);
    (label, title_start as u16..title_start as u16 + name.width)
}

fn sidebar_branch(pane: &PaneInfo, width: u16) -> String {
    let Some(project) = &pane.project else {
        return String::new();
    };
    let Some(repository) = &project.repository else {
        return match project.state {
            ProjectState::Loading => "Git loading…".into(),
            ProjectState::Error => "Git unavailable".into(),
            _ => String::new(),
        };
    };
    // Freshness owns the existing icon cell, not branch/count columns. Cached
    // facts keep their geometry and semantic ink while their status changes.
    let marker = match project.state {
        ProjectState::Ready => project
            .ci
            .as_ref()
            .and_then(|ci| ci.change_request.as_ref())
            .map_or("\u{f062c}", |request| crate::ci::request(request.state).0),
        ProjectState::Loading => "\u{f0996}",
        ProjectState::Error | ProjectState::NotRepository => "!",
    };
    if width < 2 {
        return if width == 0 {
            String::new()
        } else {
            marker.into()
        };
    }
    let badge = if project.ci.is_some() && width >= 6 {
        format!(" {} ", crate::ci::WORKFLOW)
    } else {
        String::new()
    };
    let width = width.saturating_sub(unicode_width::UnicodeWidthStr::width(badge.as_str()) as u16);
    let branch = repository.branch.as_deref().unwrap_or("detached");
    // Only observed committed totals correspond to main's branch-versus-base
    // counts. Missing comparison data is not a fabricated zero.
    let counts = repository
        .committed
        .map(|changes| format!(" +{} -{}", changes.insertions, changes.deletions))
        .unwrap_or_default();
    let reserved = unicode_width::UnicodeWidthStr::width(counts.as_str());
    let counts = if reserved + 5 <= usize::from(width) {
        counts.as_str()
    } else {
        ""
    };
    let available =
        width.saturating_sub((unicode_width::UnicodeWidthStr::width(counts) + 2) as u16);
    let branch = bkpr_tui_framework::window::fit(branch, available);
    format!("{marker} {branch}{counts}{badge}")
}

fn project_label(project: &ProjectSnapshot) -> String {
    let state = match project.state {
        ProjectState::Loading => "loading",
        ProjectState::Error => "error",
        ProjectState::NotRepository => "not a repository",
        ProjectState::Ready => "",
    };
    let Some(repository) = &project.repository else {
        return format!("Git: {state}");
    };
    let branch = repository
        .branch
        .as_deref()
        .unwrap_or(if repository.head_sha.is_some() {
            "detached"
        } else {
            "unborn"
        });
    let worktree = repository
        .root
        .file_name()
        .unwrap_or(repository.root.as_os_str())
        .to_string_lossy();
    let suffix = if state.is_empty() {
        String::new()
    } else {
        format!(" / {state}; stale")
    };
    if worktree == repository.name {
        format!("{} / {branch}{suffix}", repository.name)
    } else {
        format!("{} / {worktree} / {branch}{suffix}", repository.name)
    }
}

fn change_label(summary: &ChangeSummary) -> String {
    format!(
        "{} files +{} -{} ({} binary)",
        summary.files, summary.insertions, summary.deletions, summary.binary_files
    )
}

pub(crate) fn project_details(project: Option<&ProjectSnapshot>) -> Vec<String> {
    let Some(project) = project else {
        return vec!["Project: awaiting foreground directory".into()];
    };
    let mut lines = vec![
        format!("CWD: {}", project.cwd.display()),
        format!("Project: {}", project_label(project)),
    ];
    if let Some(error) = &project.error {
        lines.push(format!("Git error: {error}"));
    }
    if let Some(repository) = &project.repository {
        lines.extend([
            format!("Worktree: {}", repository.root.display()),
            format!("Common Git directory: {}", repository.common_dir.display()),
            format!("Worktree Git directory: {}", repository.git_dir.display()),
            format!(
                "HEAD: {}",
                repository
                    .head_sha
                    .as_deref()
                    .unwrap_or("unborn / unavailable")
            ),
            format!("Staged: {}", change_label(&repository.staged)),
            format!("Unstaged: {}", change_label(&repository.unstaged)),
            format!("Untracked: {} files", repository.untracked_files),
            format!(
                "Base ref: {}",
                repository.base_ref.as_deref().unwrap_or("unknown")
            ),
            format!(
                "Merge base: {}",
                repository.base_sha.as_deref().unwrap_or("unknown")
            ),
            format!(
                "Committed HEAD vs merge base: {}",
                repository
                    .committed
                    .as_ref()
                    .map(change_label)
                    .unwrap_or_else(|| "unknown (no suitable local base)".into())
            ),
        ]);
        if project.state != ProjectState::Ready {
            lines.push("Repository values above are last-known, not a ready result.".into());
        }
    }
    lines
}

#[cfg(test)]
fn wrapped(value: &str, width: usize) -> impl Iterator<Item = String> + '_ {
    bkpr_tui_framework::window::wrap_cells(value, width.min(usize::from(u16::MAX)) as u16)
}

fn line(
    x: u16,
    y: u16,
    width: u16,
    label: impl Into<String>,
    selected: bool,
) -> (Rect, String, bool) {
    (
        Rect {
            x,
            y,
            width,
            height: 1,
        },
        label.into(),
        selected,
    )
}
/// Resolve the shared focus and hover precedence for one pane.
pub(crate) fn pane_chrome(
    pane_id: Option<&str>,
    focused: Option<&str>,
    hovered: Option<&str>,
) -> bkpr_tui_framework::window::PaneChrome {
    use bkpr_tui_framework::window::PaneChrome;
    if pane_id.is_none_or(|id| focused == Some(id)) {
        PaneChrome::Focused
    } else if pane_id.is_some_and(|id| hovered == Some(id)) {
        PaneChrome::Hovered
    } else {
        PaneChrome::Normal
    }
}

/// Resolve a pointer-hovered sidebar target to a visible pane of the active owner.
pub(crate) fn hovered_visible_pane<'a>(
    target: Option<&'a crate::tree::Target>,
    active: crate::tree::Owner,
    rects: &[(String, Rect)],
) -> Option<&'a str> {
    let target = target?;
    if target.owner != active {
        return None;
    }
    let crate::tree::Node::Native(SidebarTarget::Pane { pane, .. }) = &target.node else {
        return None;
    };
    rects
        .iter()
        .any(|(id, _)| id == pane)
        .then_some(pane.as_str())
}

pub(crate) fn tree_popup_target(
    tree: &crate::tree::Tree,
    blocked: bool,
) -> Option<&crate::tree::Target> {
    if blocked {
        None
    } else {
        tree.hover
            .as_ref()
            .or_else(|| tree.active.then_some(tree.cursor.as_ref()).flatten())
    }
}

fn zoom_label(
    state: &Controller,
    rects: &[(String, Rect)],
    pane_graphics: &[Rect],
) -> Option<(Rect, &'static str)> {
    let pane = state.zoom_pane()?;
    let (_, rect) = rects.iter().find(|(id, _)| id == pane)?;
    // Ready raised material is the fancy zoom cue; plain/fallback borders keep
    // the text badge instead of reserving a title band over the material.
    (!pane_graphics.contains(rect))
        .then(|| bkpr_tui_framework::window::zoom_label(*rect))
        .flatten()
}

pub struct ChromeContext<'a> {
    pub size: Size,
    pub state: &'a Controller,
    pub rects: &'a [(String, Rect)],
    /// Frame text is omitted only for material-ready rectangles.
    pub pane_graphics: &'a [Rect],
    /// Rows from the passive guide's top through the sidebar's bottom.
    pub guide_rows: u16,
    /// Pointer-hovered visible pane identity, if any.
    pub hovered_pane: Option<&'a str>,
}

impl ChromeContext<'_> {
    pub(crate) fn pane_frames(
        &self,
    ) -> impl Iterator<Item = (Rect, bkpr_tui_framework::window::PaneChrome)> + Clone + '_ {
        self.rects.iter().map(|(id, rect)| {
            let chrome = pane_chrome(
                Some(id.as_str()),
                self.state.focused.as_deref(),
                self.hovered_pane,
            );
            (*rect, chrome)
        })
    }
}

/// Global sidebar presentation plus the active owner's native pane chrome.
pub(crate) struct TreeChromeContext<'a> {
    pub native: ChromeContext<'a>,
    pub tree: &'a crate::tree::Tree,
    pub active: crate::tree::Owner,
    pub popup: Option<(&'a crate::tree::Target, ColorSource)>,
}
fn focused_tree_pane(
    entry: &crate::tree::TreeRow,
    session: &crate::tree::Session,
    active: crate::tree::Owner,
) -> bool {
    let registry = &session.registry;
    let (pane, workspace, window) = match entry.kind {
        crate::tree::Kind::Native(SidebarRowKind::Graphical { index, .. }) => {
            let pane = &registry.graphical_panes[index];
            (&pane.id, Some(&pane.workspace_id), Some(&pane.window_id))
        }
        crate::tree::Kind::Native(
            SidebarRowKind::Chat { index, .. } | SidebarRowKind::ChatDetail { index },
        ) => {
            let pane = &registry.chat_panes[index];
            (&pane.id, Some(&pane.workspace_id), Some(&pane.window_id))
        }
        crate::tree::Kind::Native(
            SidebarRowKind::Pane { index, .. } | SidebarRowKind::Detail { index },
        ) => {
            let pane = &registry.panes[index];
            (
                &pane.id,
                pane.workspace_id.as_ref(),
                pane.window_id.as_ref(),
            )
        }
        _ => return false,
    };
    entry.owner == active
        && session.focused.as_ref() == Some(pane)
        && session.workspace.as_ref() == workspace
        && session.window.as_ref() == window
}

fn selected_tree_row(
    entry: &crate::tree::TreeRow,
    tree: &crate::tree::Tree,
    session: &crate::tree::Session,
    active: crate::tree::Owner,
) -> bool {
    (tree.active && entry.target.is_some() && entry.target == tree.cursor)
        || focused_tree_pane(entry, session, active)
        || (entry.owner == active
            && session.window.is_none()
            && matches!(&entry.target, Some(target)
                if matches!(&target.node, crate::tree::Node::Native(SidebarTarget::Workspace(id))
                    if session.workspace.as_ref() == Some(id))))
}

struct NativeRowContext<'a> {
    registry: &'a RegistrySnapshot,
    entry: &'a crate::tree::TreeRow,
    projects: &'a crate::project_colors::ProjectSlots,
    known: Option<&'a PaneSnapshot>,
    width: u16,
    status_width: u16,
    /// The workspace's channels need attention and this row reports it.
    attention: bool,
    chat: Option<&'a crate::tree::ChatLine>,
    row: u16,
    highlighted: bool,
}

/// Keep chrome text, hit targets, artwork and keyboard paging in one viewport.
pub(crate) fn sidebar_content_rows(sidebar: Rect, guide_rows: u16) -> usize {
    if sidebar.width == 0 {
        return 0;
    }
    usize::from(sidebar.height.saturating_sub(guide_rows).saturating_sub(2))
}

/// Thumb within the sidebar's display rows, excluding the heading and guide.
pub(crate) fn sidebar_scrollbar(
    tree: &crate::tree::Tree,
    visible: usize,
) -> Option<std::ops::Range<u16>> {
    bkpr_tui_framework::scrollbar_thumb(visible as u16, tree.rows.len(), visible, tree.scroll)
}

struct SidebarRows<'a> {
    area: Rect,
    tree: &'a crate::tree::Tree,
    popup: Option<&'a crate::tree::Target>,
    count: usize,
    width: u16,
    scrollbar: Option<std::ops::Range<u16>>,
}

impl<'a> SidebarRows<'a> {
    fn new(
        tree: &'a crate::tree::Tree,
        size: Size,
        guide_rows: u16,
        popup: Option<&'a crate::tree::Target>,
    ) -> Self {
        let area = screen_geometry(size, tree.preferred_columns).0;
        let count = sidebar_content_rows(area, guide_rows);
        let scrollbar = sidebar_scrollbar(tree, count);
        let width = area.width - u16::from(scrollbar.is_some());
        Self {
            area,
            tree,
            popup,
            count,
            width,
            scrollbar,
        }
    }

    fn status_width(&self) -> u16 {
        // Nerd glyphs occupy one text cell but need a blank cell to draw at full width.
        self.width
            .saturating_sub(u16::from(self.scrollbar.is_some()))
    }

    fn iter(&self) -> impl Iterator<Item = (usize, &'a crate::tree::TreeRow, Rect, bool)> + '_ {
        self.tree
            .rows
            .iter()
            .skip(self.tree.scroll)
            .take(self.count)
            .enumerate()
            .map(|(index, entry)| {
                let bounds = Rect {
                    x: 1,
                    y: index as u16 + 2,
                    width: self.width.saturating_sub(1),
                    height: 1,
                };
                let highlighted = self
                    .popup
                    .is_some_and(|target| entry.target.as_ref() == Some(target));
                (index, entry, bounds, highlighted)
            })
    }
}

pub(crate) struct GuideRow {
    pub prefix: Prefix,
    pub bounds: Rect,
    pub focus: Focus,
}

#[derive(Default)]
pub(crate) struct GuideProjection {
    branches: Vec<usize>,
    pub rows: Vec<GuideRow>,
}

fn sidebar_status_column(row_width: u16) -> u16 {
    row_width.saturating_sub(1)
}

pub(crate) const CHAT: &str = "\u{f0ede}";
const CHAT_ATTENTION: &str = "\u{f0b7a}";

/// Where a row reports channel attention: the chat's own icon, or the status
/// column of a workspace whose chat row isn't shown.
fn channel_attention_column(entry: &crate::tree::TreeRow, row_width: u16) -> Option<u16> {
    match entry.kind {
        crate::tree::Kind::Native(SidebarRowKind::Workspace { .. }) => {
            (entry.content_column() < row_width).then(|| sidebar_status_column(row_width))
        }
        crate::tree::Kind::Native(SidebarRowKind::Chat { .. }) => {
            (entry.icon_column() < row_width).then(|| entry.icon_column())
        }
        _ => None,
    }
}

/// Append a chat line, shortening the channel name before the attention text.
/// Returns the columns the attention text takes, relative to the line's start.
fn chat_line_label(
    line: &crate::tree::ChatLine,
    width: u16,
    label: &mut String,
) -> Option<std::ops::Range<u16>> {
    const SEPARATOR: &str = " · ";
    const SEPARATOR_WIDTH: u16 = 3;
    // Shorter names than this don't identify a channel.
    const MIN_NAME: u16 = 4;
    let Some(attention) = &line.attention else {
        SidebarCaptionPart::fit(&line.channel, width).push_to(label);
        return None;
    };
    let attention = SidebarCaptionPart::fit(attention, width);
    let name = SidebarCaptionPart::fit(
        &line.channel,
        width.saturating_sub(attention.width + SEPARATOR_WIDTH),
    );
    let mut start = 0;
    if name.width > 0 && (!name.ellipsis || name.width >= MIN_NAME) {
        name.push_to(label);
        label.push_str(SEPARATOR);
        start = name.width + SEPARATOR_WIDTH;
    }
    attention.push_to(label);
    Some(start..start + attention.width)
}

/// Shared native formatting: the registry and row list always belong to one owner.
fn native_row_label(
    kind: SidebarRowKind,
    context: NativeRowContext<'_>,
    project_spans: &mut Vec<ProjectSpan>,
    working_titles: &mut Vec<ProjectSpan>,
) -> (String, u16) {
    let NativeRowContext {
        registry,
        entry,
        projects,
        known,
        width,
        status_width,
        attention,
        chat,
        row,
        highlighted,
    } = context;
    let marker_x = entry.icon_column();
    let mut label = String::with_capacity(usize::from(width) * 2);
    entry.prefix().write_plain(&mut label, !highlighted);
    match kind {
        SidebarRowKind::Workspace { index, collapsed } => {
            let workspace = &registry.workspaces[index];
            let sources = registry
                .panes
                .iter()
                .filter(|pane| pane.workspace_id.as_ref() == Some(&workspace.id))
                .filter_map(|pane| pane.project.as_ref())
                .filter_map(|project| project.ci.as_ref());
            let available =
                if attention { status_width } else { width }.saturating_sub(entry.content_column());
            let caption_width = if attention {
                // Leave a word gap before the glyph when there is room. The
                // glyph itself ends the text row, just like a pane status.
                available.saturating_sub(2)
            } else {
                available
            };
            let badge = collapsed && sources.count() > 0 && caption_width >= 6;
            let suffix = if badge {
                3
            } else if collapsed && caption_width >= 5 {
                4
            } else {
                0
            };
            label.push_str("● ");
            let name =
                SidebarCaptionPart::fit(&workspace.name, caption_width.saturating_sub(suffix));
            name.push_to(&mut label);
            if badge {
                write!(label, " {} ", crate::ci::WORKFLOW).unwrap();
            } else if suffix > 0 {
                label.push_str(" ···");
            }
            if attention {
                let padding = available - 1 - name.width - suffix;
                label.extend(std::iter::repeat_n(' ', usize::from(padding)));
                label.push_str(CHAT_ATTENTION);
            }
        }
        SidebarRowKind::Projects { index } => {
            let workspace = &registry.workspaces[index];
            let mut repositories = Vec::new();
            for pane in &registry.panes {
                if pane.workspace_id.as_ref() != Some(&workspace.id) {
                    continue;
                }
                if let Some(project) = &pane.project
                    && let Some(repository) = &project.repository
                    && !repositories
                        .iter()
                        .any(|(identity, _, _)| *identity == &repository.common_dir)
                {
                    repositories.push((
                        &repository.common_dir,
                        repository.name.as_str(),
                        projects.slot(project),
                    ));
                }
            }
            let mut column = usize::from(entry.content_column());
            for (position, (_, name, slot)) in repositories.into_iter().enumerate() {
                if position > 0 {
                    label.push_str(" · ");
                    column += 3;
                }
                let columns = unicode_width::UnicodeWidthStr::width(name);
                if column < usize::from(width) && columns > 0 {
                    project_spans.push(ProjectSpan {
                        rect: Rect {
                            x: column as u16,
                            y: row,
                            width: columns.min(usize::from(width) - column) as u16,
                            height: 1,
                        },
                        slot,
                    });
                }
                label.push_str(name);
                column += columns;
            }
        }
        SidebarRowKind::Window {
            workspace,
            index,
            collapsed,
        } => {
            let window = &registry.workspaces[workspace].windows[index];
            if width.saturating_sub(marker_x) >= 2 {
                label.push_str("\u{e0cc} ");
                let available = width.saturating_sub(entry.content_column());
                let suffix = if collapsed && available >= 5 { 4 } else { 0 };
                SidebarCaptionPart::fit(&window.name, available.saturating_sub(suffix))
                    .push_to(&mut label);
                if suffix > 0 {
                    label.push_str(" ···");
                }
            }
        }
        SidebarRowKind::Pane { index, projected } => {
            let pane = &registry.panes[index];
            let slot = pane
                .project
                .as_ref()
                .and_then(|project| projects.slot(project));
            project_spans.push(ProjectSpan {
                rect: Rect {
                    x: marker_x,
                    y: row,
                    width: 2.min(width.saturating_sub(marker_x)),
                    height: 1,
                },
                slot,
            });
            let width =
                if pane.status == PaneStatus::Running && harness_status(pane, known).is_some() {
                    status_width
                } else {
                    width
                };
            let (text, title) = sidebar_pane_label(
                pane,
                known,
                usize::from(width.saturating_sub(entry.content_column())),
            );
            if pane.status == PaneStatus::Running
                && harness_status(pane, known).is_some_and(|status| status.state == "working")
                && !title.is_empty()
            {
                working_titles.push(ProjectSpan {
                    rect: Rect {
                        x: entry.content_column() + title.start,
                        y: row,
                        width: title.end - title.start,
                        height: 1,
                    },
                    slot,
                });
            }
            write!(label, "{} {text}", if projected { "●" } else { "◌" }).unwrap();
        }
        SidebarRowKind::Graphical { index, projected } => {
            let display = &registry.graphical_panes[index];
            label.push_str(if projected { "▣ " } else { "□ " });
            SidebarCaptionPart::fit(&display.title, width.saturating_sub(entry.content_column()))
                .push_to(&mut label);
        }
        SidebarRowKind::Chat { .. } => {
            label.push_str(if attention { CHAT_ATTENTION } else { CHAT });
            label.push(' ');
            SidebarCaptionPart::fit("Chat", width.saturating_sub(entry.content_column()))
                .push_to(&mut label);
        }
        SidebarRowKind::ChatDetail { .. } => {
            if let Some(chat) = chat {
                chat_line_label(
                    chat,
                    width.saturating_sub(entry.content_column()),
                    &mut label,
                );
            }
        }
        SidebarRowKind::Detail { index } => {
            let pane = &registry.panes[index];
            label.push_str(&sidebar_branch(
                pane,
                width.saturating_sub(entry.content_column()),
            ));
        }
        SidebarRowKind::Spacer => {}
    }
    (label, marker_x)
}
pub(crate) fn tree_chrome(
    surface: &mut UiSurface,
    context: TreeChromeContext<'_>,
    project_spans: &mut Vec<ProjectSpan>,
    working_titles: &mut Vec<ProjectSpan>,
) -> Vec<(crate::tree::Target, u16)> {
    let mut hits = Vec::new();
    render_chrome(
        surface,
        context,
        (project_spans, working_titles),
        |node, owner, row| hits.push((crate::tree::Target { owner, node }, row)),
    );
    hits
}

/// The same visible rows and owner-local grouping used by text and hit testing.
/// Session icons remain text (beekeeper/spinner), never a native pane's artwork.
pub(crate) fn tree_artwork_rows(
    tree: &crate::tree::Tree,
    size: Size,
    guide_rows: u16,
) -> impl Iterator<
    Item = (
        crate::tree::Owner,
        crate::chrome_graphics::Artwork,
        u16,
        u16,
    ),
> + '_ {
    let sidebar = screen_geometry(size, tree.preferred_columns).0;
    let available = sidebar_content_rows(sidebar, guide_rows);
    let row_width = sidebar.width - u16::from(sidebar_scrollbar(tree, available).is_some());
    tree.rows
        .iter()
        .skip(tree.scroll)
        .take(available)
        .enumerate()
        .filter_map(move |(index, row)| {
            use crate::chrome_graphics::Artwork;
            let artwork = match row.kind {
                crate::tree::Kind::Native(SidebarRowKind::Workspace { .. }) => Artwork::Hive,
                crate::tree::Kind::Native(SidebarRowKind::Pane { projected, .. }) => {
                    if projected {
                        Artwork::Bee
                    } else {
                        Artwork::BeeHidden
                    }
                }
                _ => return None,
            };
            let column = row.icon_column();
            (column + 2 <= row_width.saturating_sub(1)).then_some((
                row.owner,
                artwork,
                column,
                index as u16 + 2,
            ))
        })
}
fn render_chrome(
    surface: &mut UiSurface,
    context: TreeChromeContext<'_>,
    (project_spans, working_titles): (&mut Vec<ProjectSpan>, &mut Vec<ProjectSpan>),
    mut hit: impl FnMut(crate::tree::Node, crate::tree::Owner, u16),
) {
    let TreeChromeContext {
        native: context,
        tree,
        active,
        popup: tree_popup,
    } = context;
    let ChromeContext {
        size,
        state,
        rects,
        pane_graphics,
        guide_rows,
        ..
    } = context;
    project_spans.clear();
    working_titles.clear();
    let rows = SidebarRows::new(tree, size, guide_rows, tree_popup.map(|(target, _)| target));
    let sidebar = rows.area;
    let mut lines = Vec::new();
    // Hidden cursors still determine terminal cursor trails. Only a rendered
    // keyboard selection supplies an anchor; passive hover cards never do.
    let mut cursor = Cursor {
        x: size.cols,
        y: size.rows,
        visible: false,
        blinking: false,
        shape: CursorShape::Block,
        color: None,
    };
    if sidebar.width > 0 && sidebar.height > 0 {
        lines.push(line(
            1,
            0,
            sidebar.width.saturating_sub(1),
            if tree
                .rows
                .first()
                .is_some_and(|row| matches!(row.kind, crate::tree::Kind::Session))
            {
                "Sessions · Ctrl-Space, S"
            } else {
                "Workspaces"
            },
            false,
        ));
        if tree.sessions_len() == 1
            && let Some(session) = tree.session(active)
            && session.group.status == SessionStatus::Online
            && let Some(host) = session.group.host.as_deref()
            && sidebar.width >= 3
        {
            let host = SidebarCaptionPart::fit(host, sidebar.width - 3);
            let width = host.width + 2;
            let mut label = String::with_capacity(usize::from(width) * 4);
            label.push_str("\u{f048d} ");
            host.push_to(&mut label);
            lines.push(line(sidebar.width - width, 1, width, label, false));
        }
    }
    let row_width = rows.width;
    let status_width = rows.status_width();
    for (index, entry, bounds, highlighted) in rows.iter() {
        let Some(session) = tree.session(entry.owner) else {
            continue;
        };
        let row = bounds.y;
        let plate = highlighted
            && tree_popup.is_some_and(|(_, background)| matches!(background, ColorSource::Rgb(_)));
        let selected = tree.active && entry.target.is_some() && entry.target == tree.cursor;
        let attention = tree.channel_attention(entry);
        let attention_column = attention
            .then(|| channel_attention_column(entry, status_width))
            .flatten();
        let (mut label, marker_x) = match entry.kind {
            crate::tree::Kind::Session => (
                session_caption(
                    &session.group,
                    state.session_spinner,
                    row_width.saturating_sub(1),
                ),
                1,
            ),
            crate::tree::Kind::Native(kind) => {
                let known = match kind {
                    SidebarRowKind::Pane { index, .. } => {
                        session.snapshots.get(&session.registry.panes[index].id)
                    }
                    _ => None,
                };
                native_row_label(
                    kind,
                    NativeRowContext {
                        registry: &session.registry,
                        projects: tree.project_slots(entry.owner),
                        entry,
                        known,
                        width: row_width,
                        status_width,
                        attention: attention_column.is_some(),
                        chat: tree.chat_line(entry),
                        row,
                        highlighted,
                    },
                    project_spans,
                    working_titles,
                )
            }
        };
        if selected
            && marker_x < row_width
            && matches!(
                entry.kind,
                crate::tree::Kind::Session
                    | crate::tree::Kind::Native(
                        SidebarRowKind::Workspace { .. }
                            | SidebarRowKind::Window { .. }
                            | SidebarRowKind::Pane { .. }
                            | SidebarRowKind::Graphical { .. }
                            | SidebarRowKind::Chat { .. }
                    )
            )
        {
            cursor.x = marker_x;
            cursor.y = row;
        }
        let row_selected = selected_tree_row(entry, tree, session, active) && !plate;
        if row_selected
            && !(attention_column.is_some()
                && matches!(
                    entry.kind,
                    crate::tree::Kind::Native(SidebarRowKind::Workspace { .. })
                ))
        {
            let columns = unicode_width::UnicodeWidthStr::width(label.as_str());
            label.extend(std::iter::repeat_n(
                ' ',
                usize::from(row_width.saturating_sub(1)).saturating_sub(columns),
            ));
        }
        lines.push(line(
            1,
            row,
            row_width.saturating_sub(1),
            label,
            row_selected,
        ));
        if let Some(thumb) = &rows.scrollbar {
            let glyph = if thumb.contains(&(index as u16)) {
                "┃"
            } else {
                "│"
            };
            lines.push(line(row_width, row, 1, glyph, false));
        }
        if let Some(target) = &entry.target {
            hit(target.node.clone(), target.owner, row);
        }
    }
    let borders: Vec<_> = context
        .pane_frames()
        .filter(|(rect, _)| !pane_graphics.contains(rect))
        .collect();
    bkpr_tui_framework::window::pane_border_rows(size, &borders, &mut lines);
    if let Some((rect, label)) = zoom_label(state, rects, pane_graphics) {
        lines.push((rect, label.to_owned(), false));
    }
    surface.paint(size, lines, Some(cursor));
}

/// Product hierarchy only: the framework resolves every role against the host.
/// These spans cover our chrome frame, never a native pane's application scene.
pub(crate) fn theme_tree_chrome(
    surface: &mut UiSurface,
    theme: &Theme,
    context: TreeChromeContext<'_>,
    palette: &ProjectPalette,
    projects: &[ProjectSpan],
    (foregrounds, guides): (&mut Vec<ForegroundSpan>, &mut GuideProjection),
) {
    let TreeChromeContext {
        native: context,
        tree,
        popup: tree_popup,
        active,
    } = context;
    let ChromeContext {
        state,
        rects,
        pane_graphics,
        guide_rows,
        hovered_pane,
        ..
    } = context;
    fn activity_role(status: &ProgramStatus) -> Role {
        match status.state.as_str() {
            "idle" => Role::Success,
            "working" => Role::Warning,
            "done" => Role::Info,
            "blocked" | "error" => Role::Error,
            _ => Role::Muted,
        }
    }
    let size = surface.frame.size;
    let rows = SidebarRows::new(tree, size, guide_rows, tree_popup.map(|(target, _)| target));
    let sidebar = rows.area;
    let mut spans = Vec::new();
    let mut backgrounds = Vec::new();
    foregrounds.clear();
    guides.rows.clear();
    let muted = theme.ink(Role::Muted, false);
    spans.push(RoleSpan {
        rect: Rect {
            height: 1,
            ..sidebar
        },
        role: Role::Title,
    });
    if tree.sessions_len() == 1
        && tree.session(active).is_some_and(|session| {
            session.group.host.is_some() && session.group.status == SessionStatus::Online
        })
    {
        spans.push(RoleSpan {
            rect: Rect {
                x: 1,
                y: 1,
                width: sidebar.width.saturating_sub(1),
                height: 1,
            },
            role: Role::Muted,
        });
    }
    let row_width = rows.width;
    let status_width = rows.status_width();
    if let Some(thumb) = rows.scrollbar.clone() {
        let track = Rect {
            x: row_width,
            y: 2,
            width: 1,
            height: rows.count as u16,
        };
        let thumb = Rect {
            y: track.y + thumb.start,
            height: thumb.end - thumb.start,
            ..track
        };
        spans.push(RoleSpan {
            rect: track,
            role: Role::Muted,
        });
        if let (ColorSource::Rgb(ink), ColorSource::Rgb(matte)) = (
            theme.ink(Role::Base, false),
            theme.background(Role::Base, false),
        ) {
            foregrounds.extend(
                [(track, 20), (thumb, 40)].map(|(rect, weight)| ForegroundSpan {
                    rect,
                    foreground: ColorSource::Rgb(crate::appearance::blend(ink, matte, weight)),
                }),
            );
        }
    }
    let focus_edges = tree.visible_guide_edges(active, rects, &mut guides.branches);
    let inactive_guide_ink = crate::appearance::inactive_tree_guide_ink(theme);
    let sidebar = Rect {
        width: row_width,
        ..sidebar
    };
    for (index, entry, row_rect, highlighted) in rows.iter() {
        let row = row_rect.y;
        let Some(session) = tree.session(entry.owner) else {
            continue;
        };
        let background = if highlighted {
            tree_popup.map(|(_, background)| background)
        } else if entry.target.is_some() && entry.target == tree.hover {
            Some(theme.background(Role::Hover, false))
        } else {
            None
        };
        if row_width < rows.area.width
            && highlighted
            && let Some((_, background @ ColorSource::Rgb(_))) = tree_popup
        {
            // The joined contour leaves this cell to the text renderer.
            backgrounds.push(BackgroundSpan {
                rect: Rect {
                    x: row_width,
                    y: row,
                    width: 1,
                    height: 1,
                },
                background,
            });
        }
        if matches!(entry.kind, crate::tree::Kind::Session) {
            let rect = row_rect;
            spans.push(RoleSpan {
                rect,
                role: if entry.owner == active {
                    Role::Title
                } else {
                    Role::Base
                },
            });
            let tail_width = session_tail_width(&session.group, rect.width);
            if tail_width > 0 {
                spans.push(RoleSpan {
                    rect: Rect {
                        x: rect.x + rect.width - tail_width,
                        width: tail_width,
                        ..rect
                    },
                    role: session.group.tail_role(),
                });
            }
            if let Some(background) = background {
                backgrounds.push(BackgroundSpan { rect, background });
            }
            continue;
        }
        let crate::tree::Kind::Native(kind) = entry.kind else {
            unreachable!()
        };
        let registry = session.registry.as_ref();
        let known = match kind {
            SidebarRowKind::Pane { index, .. } => session.snapshots.get(&registry.panes[index].id),
            _ => None,
        };
        let role = match kind {
            SidebarRowKind::Workspace { .. } => Role::Title,
            SidebarRowKind::Window { .. } => Role::Base,
            SidebarRowKind::Pane { .. }
            | SidebarRowKind::Graphical { .. }
            | SidebarRowKind::Chat { .. } => {
                if focused_tree_pane(entry, session, active) {
                    Role::Title
                } else {
                    Role::Base
                }
            }
            SidebarRowKind::Projects { .. }
            | SidebarRowKind::Detail { .. }
            | SidebarRowKind::ChatDetail { .. }
            | SidebarRowKind::Spacer => Role::Muted,
        };
        spans.push(RoleSpan {
            rect: row_rect,
            role,
        });
        if matches!(kind, SidebarRowKind::ChatDetail { .. })
            && let Some(line) = tree.chat_line(entry)
            && let Some(columns) = chat_line_label(
                line,
                row_width.saturating_sub(entry.content_column()),
                &mut String::new(),
            )
        {
            spans.push(RoleSpan {
                rect: Rect {
                    x: entry.content_column() + columns.start,
                    y: row,
                    width: columns.end - columns.start,
                    height: 1,
                },
                role: Role::Warning,
            });
        }
        if tree.channel_attention(entry)
            && let Some(column) = channel_attention_column(entry, status_width)
        {
            spans.push(RoleSpan {
                rect: Rect {
                    x: column,
                    y: row,
                    width: 1,
                    height: 1,
                },
                role: Role::Warning,
            });
        }
        if let Some(background) = background {
            backgrounds.push(BackgroundSpan {
                rect: row_rect,
                background,
            });
        }
        if !highlighted {
            let index = tree.scroll + index;
            let mut focus = Focus::at(&focus_edges, index);
            if guides.branches.binary_search(&index).is_ok() {
                focus = focus.with_turn(entry.depth);
            }
            let prefix = entry.prefix();
            prefix.plain_styles(row_rect, focus, inactive_guide_ink, &mut spans, foregrounds);
            guides.rows.push(GuideRow {
                prefix,
                bounds: row_rect,
                focus,
            });
        }
        let ci_status = match kind {
            SidebarRowKind::Detail { index } => registry.panes[index]
                .project
                .as_ref()
                .and_then(|project| project.ci.as_ref())
                .map(crate::ci::state),
            SidebarRowKind::Workspace {
                index,
                collapsed: true,
            } => {
                let mut sources = registry
                    .panes
                    .iter()
                    .filter(|pane| {
                        pane.workspace_id.as_ref() == Some(&registry.workspaces[index].id)
                    })
                    .filter_map(|pane| pane.project.as_ref())
                    .filter_map(|project| project.ci.as_ref())
                    .map(crate::ci::state)
                    .peekable();
                sources
                    .peek()
                    .is_some()
                    .then(|| bkpr_protocol::CiStatus::aggregate(sources))
            }
            _ => None,
        };
        if let Some(status) = ci_status {
            let cells = &surface.frame.rows[usize::from(row)].cells[..usize::from(sidebar.width)];
            if let Some(x) = cells
                .iter()
                .position(|cell| cell.text == crate::ci::WORKFLOW)
            {
                spans.push(RoleSpan {
                    rect: Rect {
                        x: x as u16,
                        y: row,
                        width: 1,
                        height: 1,
                    },
                    role: crate::ci::role(status),
                });
            }
        }
        if let SidebarRowKind::Detail { index } = kind
            && let Some(project) = &registry.panes[index].project
            && project.state == ProjectState::Ready
            && let Some(request) = project
                .ci
                .as_ref()
                .and_then(|ci| ci.change_request.as_ref())
        {
            spans.push(RoleSpan {
                rect: Rect {
                    x: entry.content_column(),
                    y: row,
                    width: 1,
                    height: 1,
                },
                role: crate::ci::request(request.state).1,
            });
        }
        if let SidebarRowKind::Detail { index: pane_index } = kind
            && let Some(project) = &registry.panes[pane_index].project
            && project.state != ProjectState::Ready
        {
            spans.push(RoleSpan {
                rect: Rect {
                    x: entry.content_column(),
                    y: row,
                    width: 1.min(sidebar.width.saturating_sub(entry.content_column())),
                    height: 1,
                },
                role: if project.state == ProjectState::Loading {
                    Role::Warning
                } else {
                    Role::Error
                },
            });
        }
        if let SidebarRowKind::Detail { index: pane_index } = kind
            && let Some(project) = &registry.panes[pane_index].project
            && let Some(changes) = project
                .repository
                .as_ref()
                .and_then(|repository| repository.committed)
        {
            let added = changes.insertions.checked_ilog10().unwrap_or(0) as usize + 1;
            let removed = changes.deletions.checked_ilog10().unwrap_or(0) as usize + 1;
            let badge_width = if project.ci.is_some() { 3 } else { 0 };
            let available = usize::from(sidebar.width.saturating_sub(entry.content_column()))
                .saturating_sub(badge_width);
            if added + removed + 9 <= available {
                let y = row;
                let cells = &surface.frame.rows[usize::from(y)].cells[..usize::from(sidebar.width)];
                if let Some(end) = cells
                    .iter()
                    .rposition(|cell| cell.text != " " && cell.text != crate::ci::WORKFLOW)
                    && let Some(remove_x) = (end + 1).checked_sub(removed + 1)
                    && let Some(add_x) = remove_x.checked_sub(added + 2)
                    && cells[remove_x].text == "-"
                    && cells[add_x].text == "+"
                {
                    spans.push(RoleSpan {
                        rect: Rect {
                            x: add_x as u16,
                            y,
                            width: added as u16 + 1,
                            height: 1,
                        },
                        role: Role::Success,
                    });
                    spans.push(RoleSpan {
                        rect: Rect {
                            x: remove_x as u16,
                            y,
                            width: removed as u16 + 1,
                            height: 1,
                        },
                        role: Role::Error,
                    });
                }
            }
        }
        if let SidebarRowKind::Pane {
            index: pane_index, ..
        } = kind
        {
            let pane = &registry.panes[pane_index];
            if let Some(harness) = recognized_harness(pane, known) {
                spans.push(RoleSpan {
                    rect: Rect {
                        x: entry.content_column(),
                        y: row,
                        width: 2,
                        height: 1,
                    },
                    role: crate::branding::harness(harness.kind).role,
                });
            }
            if let Some(status) = harness_status(pane, known)
                && pane.status == PaneStatus::Running
                && entry.content_column() < status_width
            {
                spans.push(RoleSpan {
                    rect: Rect {
                        x: sidebar_status_column(status_width),
                        y: row,
                        width: 1,
                        height: 1,
                    },
                    role: activity_role(status),
                });
            }
        }
    }
    let sidebar = rows.area;
    for pane_chrome in [
        bkpr_tui_framework::window::PaneChrome::Normal,
        bkpr_tui_framework::window::PaneChrome::Hovered,
        bkpr_tui_framework::window::PaneChrome::Focused,
    ] {
        for (rect, chrome) in context
            .pane_frames()
            .filter(|(_, chrome)| *chrome == pane_chrome)
        {
            if pane_graphics.contains(&rect) {
                // Main's decorate_characters fills rich frame cells with the
                // original pane background. The atlas paints the opaque matte
                // outside its opening; its transparent interior must see normal
                // pane color, including the opened half of horizontal gutters.
                spans.push(RoleSpan {
                    rect,
                    role: Role::Panel,
                });
                continue;
            }
            if rect.width >= 3 && rect.height >= 3 {
                spans.extend(
                    bkpr_tui_framework::window::pane_theme_spans(rect.size(size), chrome)
                        .into_iter()
                        .map(|span| RoleSpan {
                            rect: Rect {
                                x: rect.x + span.rect.x,
                                y: rect.y + span.rect.y,
                                ..span.rect
                            },
                            role: span.role,
                        }),
                );
            }
        }
    }
    if let Some((rect, _)) = zoom_label(state, rects, pane_graphics) {
        spans.push(RoleSpan {
            rect,
            role: Role::Warning,
        });
    }
    for project in projects {
        let (role, foreground) = palette.ink(project.slot, muted);
        spans.push(RoleSpan {
            rect: project.rect,
            role,
        });
        foregrounds.push(ForegroundSpan {
            rect: project.rect,
            foreground,
        });
    }
    // The shared sidebar separator belongs to sidebar chrome in both
    // rendering modes, even though pane frame geometry starts in this cell.
    if sidebar.width > 0 && sidebar.width < size.cols {
        backgrounds.push(BackgroundSpan {
            rect: Rect {
                x: sidebar.x + sidebar.width,
                y: sidebar.y,
                width: 1,
                height: sidebar.height,
            },
            background: theme.background(Role::Base, false),
        });
    }
    for (_, entry, bounds, highlighted) in rows.iter() {
        let Some(session) = tree.session(entry.owner) else {
            continue;
        };
        let hover_bar =
            hovered_pane.is_some() && entry.target.is_some() && entry.target == tree.hover;
        // A rich attached popup owns its rounded item outline. Do not
        // extend its flat plate into the sidebar's exterior padding.
        let rich_popup = !pane_graphics.is_empty() && highlighted;
        if !rich_popup {
            let background = if highlighted {
                tree_popup.map(|(_, background)| background)
            } else if selected_tree_row(entry, tree, session, active) {
                Some(theme.background(Role::Base, true))
            } else if entry.target.is_some() && entry.target == tree.hover {
                Some(theme.background(Role::Hover, false))
            } else {
                None
            };
            if let Some(background) = background {
                backgrounds.push(BackgroundSpan {
                    rect: Rect {
                        x: sidebar.x,
                        y: bounds.y,
                        width: sidebar
                            .width
                            .saturating_add(u16::from(sidebar.width < size.cols)),
                        height: 1,
                    },
                    background,
                });
            }
        }
        if hover_bar {
            backgrounds.push(BackgroundSpan {
                rect: Rect {
                    x: sidebar.x,
                    y: bounds.y,
                    width: 1,
                    height: 1,
                },
                background: theme.ink(Role::HoverBorder, false),
            });
        }
    }
    surface.apply_theme_with_colors(theme, Role::Base, &spans, foregrounds, &backgrounds);
}
#[cfg(test)]
pub(crate) fn project_detail_lines(
    size: Size,
    form: &Form,
    registry: &RegistrySnapshot,
) -> Vec<String> {
    let width = bkpr_tui_framework::dialog::body_width(size.cols).max(1);
    let details = form
        .restore
        .as_ref()
        .and_then(|id| registry.panes.iter().find(|pane| &pane.id == id))
        .map(|pane| project_details(pane.project.as_ref()))
        .unwrap_or_else(|| vec!["Focused pane is unavailable".into()]);
    details
        .iter()
        .flat_map(|detail| wrapped(detail, width as usize))
        .collect()
}

#[cfg(test)]
mod tests {
    #[derive(Clone, Copy)]
    struct FixtureChrome<'a> {
        size: Size,
        state: &'a Controller,
        registry: &'a RegistrySnapshot,
        rects: &'a [(String, Rect)],
        pane_graphics: &'a [Rect],
        guide_rows: u16,
        sidebar_popup: Option<(&'a SidebarTarget, ColorSource)>,
    }
    impl<'a> FixtureChrome<'a> {
        fn native(self) -> ChromeContext<'a> {
            ChromeContext {
                size: self.size,
                state: self.state,
                rects: self.rects,
                pane_graphics: self.pane_graphics,
                guide_rows: self.guide_rows,
                hovered_pane: None,
            }
        }
        fn native_with_hovered(self, hovered_pane: Option<&'a str>) -> ChromeContext<'a> {
            let mut context = self.native();
            context.hovered_pane = hovered_pane;
            context
        }
    }
    const FIXTURE_OWNER: crate::tree::Owner = crate::tree::Owner {
        slot: 0,
        generation: 1,
    };
    fn fixture_tree<'a>(
        context: &FixtureChrome<'_>,
        pane_status: impl Fn(&str) -> Option<&'static str>,
        snapshot: impl Fn(&str) -> Option<&'a PaneSnapshot>,
        history: impl Fn(&str) -> Option<(u64, u64)>,
    ) -> crate::tree::Tree {
        use std::{collections::HashMap, sync::Arc};
        let mut tree = crate::tree::Tree::new();
        let state = context.state;
        tree.reconcile(
            vec![Arc::new(crate::tree::Session {
                owner: FIXTURE_OWNER,
                can_stop: true,
                project_host: Default::default(),
                group: SessionGroup {
                    name: "fixture".into(),
                    host: None,
                    status: SessionStatus::Online,
                    detail: String::new(),
                },
                registry: Arc::new(context.registry.clone()),
                rows: state.sidebar.rows.clone().into(),
                workspace: state.workspace.clone(),
                window: state.window.clone(),
                focused: state.focused.clone(),
                snapshots: Arc::new(
                    context
                        .registry
                        .panes
                        .iter()
                        .filter_map(|pane| {
                            snapshot(&pane.id)
                                .cloned()
                                .map(|snapshot| (pane.id.clone(), snapshot))
                        })
                        .collect::<HashMap<_, _>>(),
                ),
                statuses: Arc::new(
                    context
                        .registry
                        .panes
                        .iter()
                        .filter_map(|pane| {
                            pane_status(&pane.id).map(|status| (pane.id.clone(), status))
                        })
                        .collect(),
                ),
                history: Arc::new(
                    context
                        .registry
                        .panes
                        .iter()
                        .filter_map(|pane| {
                            history(&pane.id).map(|history| (pane.id.clone(), history))
                        })
                        .collect(),
                ),
            })],
            FIXTURE_OWNER,
        );
        let qualify = |native| crate::tree::Target {
            owner: FIXTURE_OWNER,
            node: crate::tree::Node::Native(native),
        };
        tree.active = state.sidebar.active;
        tree.cursor = state.sidebar.cursor.clone().map(qualify);
        tree.hover = state.sidebar.hover.clone().map(qualify);
        tree.preferred_columns = state.sidebar.preferred_columns;
        let height = sidebar_content_rows(
            screen_geometry(context.size, tree.preferred_columns).0,
            context.guide_rows,
        );
        tree.viewport(height);
        tree.scroll = state.sidebar.scroll;
        tree
    }
    fn paint_fixture<'a>(
        surface: &mut UiSurface,
        context: FixtureChrome<'_>,
        pane_status: impl Fn(&str) -> Option<&'static str>,
        snapshot: impl Fn(&str) -> Option<&'a PaneSnapshot>,
        history: impl Fn(&str) -> Option<(u64, u64)>,
        projects: &mut Vec<ProjectSpan>,
    ) -> Vec<(SidebarTarget, u16)> {
        let tree = fixture_tree(&context, &pane_status, &snapshot, &history);
        let popup = context.sidebar_popup.map(|(target, color)| {
            (
                crate::tree::Target {
                    owner: FIXTURE_OWNER,
                    node: crate::tree::Node::Native(target.clone()),
                },
                color,
            )
        });
        tree_chrome(
            surface,
            TreeChromeContext {
                native: context.native(),
                tree: &tree,
                active: FIXTURE_OWNER,
                popup: popup.as_ref().map(|(target, color)| (target, *color)),
            },
            projects,
            &mut Vec::new(),
        )
        .into_iter()
        .filter_map(|(target, row)| match target.node {
            crate::tree::Node::Native(native) => Some((native, row)),
            _ => None,
        })
        .collect()
    }
    fn style_fixture<'a>(
        surface: &mut UiSurface,
        theme: &Theme,
        context: FixtureChrome<'_>,
        snapshot: impl Fn(&str) -> Option<&'a PaneSnapshot>,
        palette: &ProjectPalette,
        projects: &[ProjectSpan],
        foregrounds: &mut Vec<ForegroundSpan>,
    ) {
        let tree = fixture_tree(&context, |_| None, &snapshot, |_| None);
        let popup = context.sidebar_popup.map(|(target, color)| {
            (
                crate::tree::Target {
                    owner: FIXTURE_OWNER,
                    node: crate::tree::Node::Native(target.clone()),
                },
                color,
            )
        });
        theme_tree_chrome(
            surface,
            theme,
            TreeChromeContext {
                native: context.native(),
                tree: &tree,
                active: FIXTURE_OWNER,
                popup: popup.as_ref().map(|(target, color)| (target, *color)),
            },
            palette,
            projects,
            (foregrounds, &mut Default::default()),
        );
    }

    fn session_fixture(
        owner: crate::tree::Owner,
        label: &str,
    ) -> std::sync::Arc<crate::tree::Session> {
        let (mut pane, snapshot) = capture_fixture();
        pane.title = label.into();
        pane.project = Some(project_fixture());
        let registry = capture_registry(&pane);
        let state = Controller::new(&registry);
        std::sync::Arc::new(crate::tree::Session {
            owner,
            can_stop: true,
            project_host: Default::default(),
            group: super::SessionGroup {
                name: label.into(),
                host: None,
                status: super::SessionStatus::Online,
                detail: format!("{label} session details"),
            },
            registry: std::sync::Arc::new(registry),
            rows: state.sidebar.rows.clone().into(),
            workspace: state.workspace,
            window: state.window,
            focused: state.focused,
            snapshots: std::sync::Arc::new(std::collections::HashMap::from([(pane.id, snapshot)])),
            statuses: Default::default(),
            history: Default::default(),
        })
    }

    #[test]
    fn sidebar_project_names_and_pane_icons_share_global_host_qualified_slots() {
        use crate::project_colors::ProjectHost;
        use crate::tree::{Owner, Tree};
        let active = Owner {
            slot: 0,
            generation: 1,
        };
        let other = Owner {
            slot: 1,
            generation: 1,
        };
        let first = session_fixture(active, "local");
        let mut second = session_fixture(other, "remote");
        std::sync::Arc::get_mut(&mut second).unwrap().project_host = ProjectHost::Remote {
            destination: "builder".into(),
            ssh_config: None,
        };
        let state = Controller::new(&first.registry);
        let mut tree = Tree::new();
        tree.reconcile(vec![first.clone(), second], active);
        let mut surface = capture_surface();
        let size = surface.frame.size;
        let mut projects = Vec::new();
        super::tree_chrome(
            &mut surface,
            super::TreeChromeContext {
                native: ChromeContext {
                    size,
                    state: &state,
                    rects: &[],
                    pane_graphics: &[],
                    guide_rows: 0,
                    hovered_pane: None,
                },
                tree: &tree,
                active,
                popup: None,
            },
            &mut projects,
            &mut Vec::new(),
        );
        // Each owner contributes a repository caption and its pane marker.
        assert_eq!(
            projects.iter().filter(|span| span.slot == Some(0)).count(),
            2
        );
        assert_eq!(
            projects.iter().filter(|span| span.slot == Some(1)).count(),
            2
        );
    }

    #[test]
    fn unified_tree_uses_owner_metadata_and_one_geometry_for_hits_cursor_and_artwork() {
        use crate::tree::{Node, Owner, Target, Tree};
        let first = Owner {
            slot: 0,
            generation: 4,
        };
        let second = Owner {
            slot: 1,
            generation: 8,
        };
        let local = session_fixture(first, "local-native");
        let foreign = session_fixture(second, "foreign-native");
        let size = Size {
            rows: 40,
            ..capture_surface().frame.size
        };
        let mut tree = Tree::new();
        tree.reconcile(vec![local.clone(), foreign.clone()], first);
        tree.viewport(sidebar_content_rows(screen_geometry(size, None).0, 0));
        tree.enter();
        let target = Target {
            owner: second,
            node: Node::Native(SidebarTarget::Pane {
                workspace: "work".into(),
                pane: foreign.registry.panes[0].id.clone(),
            }),
        };
        tree.select(target.clone());
        let state = Controller::new(&local.registry);
        let mut surface = UiSurface::new(size);
        let hits = super::tree_chrome(
            &mut surface,
            super::TreeChromeContext {
                native: ChromeContext {
                    size,
                    state: &state,
                    rects: &[],
                    pane_graphics: &[],
                    guide_rows: 0,
                    hovered_pane: None,
                },
                tree: &tree,
                active: first,
                popup: Some((&target, ColorSource::Rgb([40, 50, 60]))),
            },
            &mut Vec::new(),
            &mut Vec::new(),
        );
        assert!(matches!(&hits[0], (Target { owner, node: Node::Session }, 2) if *owner == first));
        let native_row = hits.iter().find(|(hit, _)| hit == &target).unwrap().1;
        let text: String = surface.frame.rows[usize::from(native_row)]
            .cells
            .iter()
            .map(|cell| cell.text.as_str())
            .collect();
        assert!(text.contains("foreign-native"));
        assert!(!text.contains("local-native"));
        assert_eq!(
            surface.frame.cursor.y, native_row,
            "Detail rows cannot move the icon anchor"
        );
        let (_, _, column, row) = super::tree_artwork_rows(&tree, size, 0)
            .find(|(owner, artwork, _, row)| {
                *owner == second
                    && *artwork == crate::chrome_graphics::Artwork::Bee
                    && *row == native_row
            })
            .unwrap();
        assert_eq!(
            (surface.frame.cursor.x, surface.frame.cursor.y),
            (column, row)
        );
        assert!(hits.iter().any(|(hit, _)| hit.owner == first));
        assert!(hits.iter().any(|(hit, _)| hit.owner == second));
        let mut theme = Theme::default();
        crate::appearance::update_theme(&mut theme, &Default::default());
        super::theme_tree_chrome(
            &mut surface,
            &theme,
            super::TreeChromeContext {
                native: ChromeContext {
                    size,
                    state: &state,
                    rects: &[],
                    pane_graphics: &[],
                    guide_rows: 0,
                    hovered_pane: None,
                },
                tree: &tree,
                active: first,
                popup: Some((&target, ColorSource::Rgb([40, 50, 60]))),
            },
            &ProjectPalette::default(),
            &[],
            (&mut Vec::new(), &mut Default::default()),
        );
        assert_eq!(
            surface.frame.rows[usize::from(native_row)].cells[1]
                .style
                .background_source,
            ColorSource::Rgb([40, 50, 60])
        );
        let local_row = hits
            .iter()
            .find(|(hit, _)| hit.owner == first && hit.node == target.node)
            .unwrap()
            .1;
        assert_ne!(
            surface.frame.rows[usize::from(local_row)].cells[1]
                .style
                .background_source,
            ColorSource::Rgb([40, 50, 60])
        );
    }

    #[test]
    fn workspace_badge_shares_the_pane_status_column_with_or_without_scrollbar() {
        use crate::tree::Tree;
        use std::sync::Arc;

        let mut session = session_fixture(FIXTURE_OWNER, "local");
        let model = Arc::get_mut(&mut session).unwrap();
        let registry = Arc::get_mut(&mut model.registry).unwrap();
        registry.panes[0].harness_status = Some(working_record(None));
        registry.workspaces[0].name = "workspace".repeat(6);
        let workspace_id = registry.workspaces[0].id.clone();
        let state = Controller::new(&session.registry);
        let mut tree = Tree::new();
        tree.reconcile(vec![session], FIXTURE_OWNER);
        let mut surface = capture_surface();
        let size = surface.frame.size;
        let workspace = crate::tree::Node::Native(SidebarTarget::Workspace(workspace_id.clone()));
        let narrow = tree
            .rows
            .iter()
            .find(|row| {
                row.target
                    .as_ref()
                    .is_some_and(|target| target.node == workspace)
            })
            .unwrap()
            .content_column()
            + 1;
        let scroll_guide_rows = size.rows - tree.rows.len() as u16 - 1;
        for (columns, guide_rows, scrolled) in [
            (None, 0, false),
            (None, scroll_guide_rows, true),
            (Some(narrow), 0, false),
        ] {
            tree.preferred_columns = columns;
            let sidebar = screen_geometry(size, columns).0;
            let available = sidebar_content_rows(sidebar, guide_rows);
            tree.viewport(available);
            tree.scroll = 0;
            assert_eq!(
                super::sidebar_scrollbar(&tree, available).is_some(),
                scrolled
            );
            tree.set_chat_lines(
                FIXTURE_OWNER,
                chat_lines([(
                    workspace_id.clone(),
                    needs_attention("#desk", "1 needs attention"),
                )]),
            );
            let hits = super::tree_chrome(
                &mut surface,
                super::TreeChromeContext {
                    native: ChromeContext {
                        size,
                        state: &state,
                        rects: &[],
                        pane_graphics: &[],
                        guide_rows,
                        hovered_pane: None,
                    },
                    tree: &tree,
                    active: FIXTURE_OWNER,
                    popup: None,
                },
                &mut Vec::new(),
                &mut Vec::new(),
            );
            let row = hits
                .iter()
                .find(|(target, _)| target.owner == FIXTURE_OWNER && target.node == workspace)
                .unwrap()
                .1;
            let col = sidebar.width - 1 - 2 * u16::from(scrolled);
            let col = usize::from(col);
            let row = usize::from(row);
            let cells = &surface.frame.rows;
            assert_eq!(cells[row].cells[col].text, "\u{f0b7a}");
            assert_eq!(cells[row].cells[col].width, 1);
            let right = &cells[row].cells[col + 1];
            if columns.is_none() {
                assert_eq!(cells[row].cells[col - 1].text, " ");
                assert_eq!(cells[row].cells[col - 2].text, "…");
                let pane = cells
                    .iter()
                    .find(|pane| pane.cells[col].text == "\u{f0150}")
                    .expect("visible pane uses the same status column");
                assert_eq!(pane.cells[col].width, 1);
                assert_eq!(pane.cells[col + 1].text, " ");
            } else {
                assert_eq!(cells[row].cells[col - 2].text, "●");
                assert_eq!(cells[row].cells[col - 1].text, " ");
            }
            assert_eq!(right.text, " ");
            if scrolled {
                assert!(matches!(cells[row].cells[col + 2].text.as_str(), "┃" | "│"));
            }
        }
    }

    #[test]
    fn a_chat_row_leads_its_workspace_with_its_own_icon_and_reports_attention() {
        use crate::tree::{Node, Target, Tree};
        let (pane, _) = capture_fixture();
        let mut registry = capture_registry(&pane);
        let workspace = registry.workspaces[0].id.clone();
        registry.workspaces[0].windows.insert(
            0,
            window(
                "chat-window",
                Some(LayoutNode::Chat {
                    pane_id: "chat".into(),
                }),
            ),
        );
        registry.chat_panes.push(ChatPaneInfo {
            id: "chat".into(),
            workspace_id: workspace.clone(),
            window_id: "chat-window".into(),
        });
        let state = Controller::new(&registry);
        assert_eq!(state.focused.as_ref(), Some(&pane.id));
        let mut session = session_fixture(FIXTURE_OWNER, "local");
        let model = std::sync::Arc::get_mut(&mut session).unwrap();
        model.rows = state.sidebar.rows.clone().into();
        model.registry = std::sync::Arc::new(registry);
        let mut tree = Tree::new();
        tree.reconcile(vec![session], FIXTURE_OWNER);
        let mut surface = capture_surface();
        let size = surface.frame.size;
        let chat = Node::Native(SidebarTarget::Pane {
            workspace: workspace.clone(),
            pane: "chat".into(),
        });
        let shell = Node::Native(SidebarTarget::Pane {
            workspace: workspace.clone(),
            pane: pane.id.clone(),
        });
        let owner = Node::Native(SidebarTarget::Workspace(workspace.clone()));
        let mut paint = |tree: &Tree| {
            let hits = super::tree_chrome(
                &mut surface,
                super::TreeChromeContext {
                    native: ChromeContext {
                        size,
                        state: &state,
                        rects: &[],
                        pane_graphics: &[],
                        guide_rows: 0,
                        hovered_pane: None,
                    },
                    tree,
                    active: FIXTURE_OWNER,
                    popup: None,
                },
                &mut Vec::new(),
                &mut Vec::new(),
            );
            let rows = &surface.frame.rows;
            let mut painted = HashMap::<_, Vec<_>>::new();
            for (target, row) in hits {
                let text = rows[usize::from(row)]
                    .cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>();
                painted.entry(target.node).or_default().push((row, text));
            }
            painted
        };
        let second = |rows: &HashMap<Node, Vec<(u16, String)>>| rows[&chat][1].1.clone();
        tree.set_chat_lines(
            FIXTURE_OWNER,
            chat_lines([(
                workspace.clone(),
                crate::tree::ChatLine {
                    channel: "#desk".into(),
                    ..Default::default()
                },
            )]),
        );
        let rows = paint(&tree);
        let (chat_row, text) = rows[&chat][0].clone();
        assert!(text.contains("\u{f0ede} Chat"), "{text}");
        assert_eq!(chat_row + 2, rows[&shell][0].0, "the chat has two lines");
        assert!(second(&rows).trim_end().ends_with("#desk"));
        assert!(
            super::tree_artwork_rows(&tree, size, 0).all(|(_, _, _, row)| row != chat_row),
            "a chat has no bee"
        );

        tree.set_chat_lines(
            FIXTURE_OWNER,
            chat_lines([(workspace, needs_attention("#desk", "2 need attention"))]),
        );
        let rows = paint(&tree);
        assert!(second(&rows).contains("#desk · 2 need attention"));
        assert!(rows[&chat][0].1.contains("\u{f0b7a} Chat"));
        assert!(!rows[&owner][0].1.contains('\u{f0b7a}'));

        tree.select(Target {
            owner: FIXTURE_OWNER,
            node: owner.clone(),
        });
        tree.fold(Some(true));
        let rows = paint(&tree);
        assert!(!rows.contains_key(&chat));
        assert!(rows[&owner][0].1.contains('\u{f0b7a}'));
    }

    fn needs_attention(channel: &str, attention: &str) -> crate::tree::ChatLine {
        crate::tree::ChatLine {
            channel: channel.into(),
            attention: Some(attention.into()),
            ..Default::default()
        }
    }

    fn chat_lines<const N: usize>(
        workspaces: [(String, crate::tree::ChatLine); N],
    ) -> crate::tree::ChatLines {
        crate::tree::ChatLines {
            catalog: crate::tree::ChatCatalog::Ready,
            workspaces: workspaces.into(),
        }
    }

    #[test]
    fn a_narrow_chat_line_keeps_its_attention_longer_than_its_channel() {
        use unicode_width::UnicodeWidthStr as _;
        let line = needs_attention("#a-long-channel", "2 need attention");
        for (width, expected) in [
            (40, "#a-long-channel · 2 need attention"),
            (24, "#a-l… · 2 need attention"),
            (22, "2 need attention"),
            (8, "2 need …"),
            (0, ""),
        ] {
            let mut label = String::new();
            let columns = super::chat_line_label(&line, width, &mut label).unwrap();
            assert_eq!(label, expected);
            assert_eq!(usize::from(columns.end), label.width());
        }
        let quiet = crate::tree::ChatLine {
            channel: "#a-long-channel".into(),
            ..Default::default()
        };
        let mut label = String::new();
        assert_eq!(super::chat_line_label(&quiet, 6, &mut label), None);
        assert_eq!(label, "#a-lo…");
    }

    #[test]
    fn a_split_chat_nests_with_its_sibling_under_their_window() {
        use crate::tree::{Node, Tree};
        let (pane, _) = capture_fixture();
        let mut registry = capture_registry(&pane);
        let workspace = registry.workspaces[0].id.clone();
        let window_id = registry.workspaces[0].windows[0].id.clone();
        let shared = &mut registry.workspaces[0].windows[0];
        shared.layout = Some(split_leaf(
            shared.layout.take(),
            &pane.id,
            LayoutNode::Chat {
                pane_id: "chat".into(),
            },
            Axis::Horizontal,
        ));
        registry.workspaces[0].windows.push(window("empty", None));
        registry.chat_panes.push(ChatPaneInfo {
            id: "chat".into(),
            workspace_id: workspace.clone(),
            window_id: window_id.clone(),
        });
        let state = Controller::new(&registry);
        let mut session = session_fixture(FIXTURE_OWNER, "local");
        let model = std::sync::Arc::get_mut(&mut session).unwrap();
        model.rows = state.sidebar.rows.clone().into();
        model.registry = std::sync::Arc::new(registry);
        let mut tree = Tree::new();
        tree.reconcile(vec![session], FIXTURE_OWNER);
        let place = |id: &str| {
            let node = Node::Native(SidebarTarget::Pane {
                workspace: workspace.clone(),
                pane: id.into(),
            });
            tree.rows
                .iter()
                .find(|row| {
                    row.target
                        .as_ref()
                        .is_some_and(|target| target.node == node)
                })
                .map(|row| (row.parent.clone().map(|parent| parent.node), row.depth))
                .unwrap()
        };
        let (parent, depth) = place("chat");
        assert_eq!(
            parent,
            Some(Node::Native(SidebarTarget::Window {
                workspace: workspace.clone(),
                window: window_id,
            }))
        );
        assert_eq!(place(&pane.id), (parent, depth));
    }

    fn caption_group(name: &str, host: Option<&str>, status: SessionStatus) -> SessionGroup {
        SessionGroup {
            name: name.into(),
            host: host.map(str::to_owned),
            status,
            detail: String::new(),
        }
    }

    #[test]
    fn remote_host_is_a_separate_muted_tail_and_status_replaces_its_icon() {
        use bkpr_tui_framework::Role;
        use unicode_width::UnicodeWidthStr as _;
        for (status, icon, role) in [
            (SessionStatus::Online, '\u{f048d}', Role::Muted),
            (SessionStatus::Queued, '\u{f0150}', Role::Muted),
            (SessionStatus::Connecting, '\u{f0aa1}', Role::Warning),
            (SessionStatus::Reconnecting, '\u{f0aa1}', Role::Warning),
            (SessionStatus::Activating, '\u{f0aa1}', Role::Warning),
            (SessionStatus::Offline, '\u{f048e}', Role::Error),
            (SessionStatus::Rejected, '\u{f048e}', Role::Error),
        ] {
            let group = caption_group("literal/session:name", Some("user@host"), status);
            let caption = super::session_caption(&group, '\u{f0aa1}', 40);
            assert!(caption.starts_with("\u{f14e2} literal/session:name "));
            assert!(caption.ends_with(&format!("{icon} user@host")));
            assert_eq!(caption.matches(icon).count(), 1);
            assert_eq!(caption.width(), 40);
            let tail = super::session_tail_width(&group, 40);
            assert_eq!(
                caption[..caption.find(icon).unwrap()].width(),
                usize::from(40 - tail)
            );
            assert_eq!(group.tail_role(), role);
            if status != SessionStatus::Online {
                assert!(!caption.contains('\u{f048d}'));
            }
        }
    }

    #[test]
    fn local_sessions_have_no_host_tail_and_pending_status_stays_icon_only() {
        let mut group = caption_group("local", None, SessionStatus::Online);
        assert_eq!(
            super::session_caption(&group, '\u{f0aa1}', 7),
            "\u{f14e2} local"
        );
        assert_eq!(super::session_tail_width(&group, 7), 0);
        for (status, icon) in [
            (SessionStatus::Queued, '\u{f0150}'),
            (SessionStatus::Connecting, '\u{f0aa1}'),
            (SessionStatus::Offline, '\u{f0c5f}'),
        ] {
            group.status = status;
            let caption = super::session_caption(&group, '\u{f0aa1}', 12);
            assert!(caption.starts_with("\u{f14e2} local "));
            assert!(caption.ends_with(icon));
            assert_eq!(super::session_tail_width(&group, 12), 1);
        }
    }

    #[test]
    fn long_hosts_cannot_crowd_out_session_names_and_short_names_release_space() {
        use unicode_width::UnicodeWidthStr as _;
        let group = caption_group(
            "session-with-a-long-name",
            Some("host-with-a-long-name"),
            SessionStatus::Online,
        );
        let caption = super::session_caption(&group, ' ', 18);
        let (name, host) = caption["\u{f14e2} ".len()..]
            .split_once('\u{f048d}')
            .unwrap();
        assert!(name.trim_end().width() >= 7);
        assert!(name.trim_end().ends_with('…'));
        assert!(host.ends_with('…'));
        assert!(name.ends_with(' '));
        let short = caption_group("x", group.host.as_deref(), SessionStatus::Online);
        assert!(super::session_tail_width(&short, 18) > super::session_tail_width(&group, 18));
    }

    #[test]
    fn narrow_and_cjk_captions_keep_whole_glyphs_root_and_exact_tail_geometry() {
        use unicode_width::UnicodeWidthStr as _;
        for host in [None, Some("遠隔e\u{301}計算機"), Some("👩‍💻開発")] {
            for status in [
                SessionStatus::Queued,
                SessionStatus::Connecting,
                SessionStatus::Online,
                SessionStatus::Offline,
                SessionStatus::Rejected,
            ] {
                let group = caption_group("開発e\u{301}👩‍💻作業", host, status);
                for width in 0..40 {
                    let caption = super::session_caption(&group, '\u{f0aa1}', width);
                    assert_eq!(caption.width(), usize::from(width), "{caption:?}");
                    if width > 0 {
                        assert!(caption.starts_with('\u{f14e2}'));
                    }
                    if width >= 2 {
                        assert!(caption.starts_with("\u{f14e2} "));
                    }
                    let tail = super::session_tail_width(&group, width);
                    if width < 5 {
                        assert_eq!(tail, 0);
                    }
                    if tail > 0 {
                        let icon = group.tail_icon('\u{f0aa1}').unwrap();
                        let start = caption.find(icon).unwrap();
                        assert_eq!(caption[..start].width(), usize::from(width - tail));
                        assert!(caption[..start].ends_with(' '));
                    }
                    for (index, ch) in caption.char_indices() {
                        if ch == '\u{301}' {
                            assert!(caption[..index].ends_with('e'));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn sidebar_item_names_ellipsis_at_unicode_boundaries_without_marking_exact_fits() {
        for (name, budget, expected) in [
            ("e\u{301}日x", 0, ""),
            ("e\u{301}日x", 1, "…"),
            ("e\u{301}日x", 2, "e\u{301}…"),
            ("e\u{301}日x", 3, "e\u{301}…"),
            ("e\u{301}日x", 4, "e\u{301}日x"),
            ("日本", 1, "…"),
            ("日本", 2, "…"),
            ("日本", 3, "日…"),
            ("日本", 4, "日本"),
            ("abc", 3, "abc"),
            ("abcd", 3, "ab…"),
            ("👩‍💻", 2, "👩‍💻"),
            ("👨‍👩‍👧‍👦", 2, "👨‍👩‍👧‍👦"),
            ("🇫🇷", 2, "🇫🇷"),
            ("1\u{fe0f}\u{20e3}", 2, "1\u{fe0f}\u{20e3}"),
            ("♥\u{fe0f}", 2, "♥\u{fe0f}"),
            ("👩‍💻x", 1, "…"),
            ("👩‍💻x", 2, "…"),
            ("👩‍💻x", 3, "👩‍💻x"),
            ("👩‍💻x", 4, "👩‍💻x"),
            ("👩‍💻x", 5, "👩‍💻x"),
            ("👩‍💻xyz", 4, "👩‍💻x…"),
        ] {
            let (mut pane, _) = capture_fixture();
            pane.harness = None;
            pane.title = name.into();
            let mut registry = capture_registry(&pane);
            registry.workspaces[0].name = name.into();
            registry.workspaces[0].windows[0].name = name.into();
            registry.workspaces[0].windows.push(window("other", None));
            let mut sibling = pane.clone();
            sibling.id = "sibling".into();
            registry.panes.push(sibling);
            for target in [
                SidebarTarget::Workspace("work".into()),
                SidebarTarget::Window {
                    workspace: "work".into(),
                    window: "work-window".into(),
                },
                SidebarTarget::Pane {
                    workspace: "work".into(),
                    pane: pane.id.clone(),
                },
            ] {
                let mut state = Controller::new(&registry);
                let mut surface = capture_surface();
                let context = FixtureChrome {
                    size: surface.frame.size,
                    state: &state,
                    registry: &registry,
                    rects: &[],
                    pane_graphics: &[],
                    guide_rows: 0,
                    sidebar_popup: None,
                };
                let tree = fixture_tree(&context, |_| None, |_| None, |_| None);
                let entry = tree
                    .rows
                    .iter()
                    .find(|entry| {
                        entry.target.as_ref().is_some_and(|candidate| {
                            candidate.node == crate::tree::Node::Native(target.clone())
                        })
                    })
                    .unwrap();
                let start = entry.content_column();
                let width = start + budget;
                state.sidebar.preferred_columns = Some(width);
                let size = surface.frame.size;
                let hits = paint_fixture(
                    &mut surface,
                    FixtureChrome {
                        size,
                        state: &state,
                        registry: &registry,
                        rects: &[],
                        pane_graphics: &[],
                        guide_rows: 0,
                        sidebar_popup: None,
                    },
                    |_| None,
                    |_| None,
                    |_| None,
                    &mut Vec::new(),
                );
                let row = hits.iter().find(|(hit, _)| hit == &target).unwrap().1;
                let visible = surface.frame.rows[usize::from(row)].cells
                    [usize::from(start)..usize::from(width)]
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>();
                assert_eq!(
                    visible.trim_end(),
                    expected,
                    "{target:?}, {name:?}, {budget}"
                );
            }
            let group = caption_group(name, None, SessionStatus::Online);
            let caption = super::session_caption(&group, ' ', budget + 2);
            assert_eq!(caption["\u{f14e2} ".len()..].trim_end(), expected);
        }
    }

    #[test]
    fn wrapped_details_keep_joined_emoji_and_combining_clusters_whole() {
        let wrap = |text, width| super::wrapped(text, width).collect::<Vec<_>>();
        assert_eq!(wrap("a👩‍💻e\u{301}界", 3), ["a👩‍💻", "e\u{301}界"]);
        assert_eq!(wrap("👩‍💻x", 2), ["👩‍💻", "x"]);
        assert_eq!(wrap("a👩‍💻e\u{301}", 1), ["a", "e\u{301}"]);
        assert!(wrap("👩‍💻", 0).is_empty());
    }

    #[test]
    fn joined_emoji_title_span_ends_before_right_aligned_activity() {
        let (mut pane, snapshot) = capture_fixture();
        pane.title = "👩‍💻xy".into();
        pane.harness_status = Some(working_record(Some("claude")));
        let prefix_width = 2;
        let status_width = bkpr_tui_framework::text_width(pane_activity(&pane, Some(&snapshot)));
        for (budget, expected) in [(1, "…"), (2, "…"), (3, "👩‍💻…"), (4, "👩‍💻xy")]
        {
            let width = prefix_width + budget + status_width;
            let (label, title) = sidebar_pane_label(&pane, Some(&snapshot), width);
            let mut surface = capture_surface();
            let size = Size {
                cols: width as u16,
                rows: 1,
                ..surface.frame.size
            };
            surface.paint(
                size,
                vec![(
                    Rect {
                        x: 0,
                        y: 0,
                        width: width as u16,
                        height: 1,
                    },
                    label,
                    false,
                )],
                None,
            );
            let cells = &surface.frame.rows[0].cells;
            let text: String = cells[usize::from(title.start)..usize::from(title.end)]
                .iter()
                .map(|cell| cell.text.as_str())
                .collect();
            assert_eq!(text, expected);
            assert_eq!(usize::from(title.start), prefix_width);
            assert!(usize::from(title.end) <= width - status_width);
            let status: String = cells[width - status_width..]
                .iter()
                .map(|cell| cell.text.as_str())
                .collect();
            assert_eq!(status, pane_activity(&pane, Some(&snapshot)));
        }
    }

    #[test]
    fn sidebar_hidden_cursor_tracks_navigation_icons_and_item_not_details() {
        let (mut pane, snapshot) = capture_fixture();
        pane.project = Some(project_fixture());
        let mut registry = capture_registry(&pane);
        registry.workspaces[0]
            .windows
            .push(window("other-window", None));
        let mut sibling = pane.clone();
        sibling.id = "sibling".into();
        registry.panes.push(sibling);
        let size = Size {
            rows: 9,
            ..capture_surface().frame.size
        };
        let mut surface = UiSurface::new(size);
        let mut state = Controller::new(&registry);
        state.sidebar.enter();
        state
            .sidebar
            .select(SidebarTarget::Workspace("work".into()));
        let (sidebar, _) = screen_geometry(size, state.sidebar.preferred_columns);
        let guide_rows = 2;
        state
            .sidebar
            .viewport(sidebar_content_rows(sidebar, guide_rows));
        for (index, icon) in ["●", "\u{e0cc}", "●"].into_iter().enumerate() {
            let popup = state.sidebar.cursor.clone().unwrap();
            let hits = paint_fixture(
                &mut surface,
                FixtureChrome {
                    size,
                    state: &state,
                    registry: &registry,
                    rects: &[],
                    pane_graphics: &[],
                    guide_rows,
                    sidebar_popup: Some((&popup, ColorSource::Rgb([40, 50, 60]))),
                },
                |_| None,
                |_| Some(&snapshot),
                |_| None,
                &mut Vec::new(),
            );
            let row = hits.iter().find(|(target, _)| target == &popup).unwrap().1;
            let column = surface.frame.rows[usize::from(row)]
                .cells
                .iter()
                .position(|cell| cell.text == icon)
                .unwrap() as u16;
            let cursor = &surface.frame.cursor;
            assert_eq!((cursor.x, cursor.y), (column, row));
            assert!(!cursor.visible);
            if index == 2 {
                // The same target's branch-detail row is painted immediately
                // below the item, but must not become its physical anchor.
                assert!(hits.iter().any(|(target, y)| target == &popup && *y > row));
            }
            state.sidebar.navigate(1);
        }
        state.sidebar.active = false;
        paint_fixture(
            &mut surface,
            FixtureChrome {
                size,
                state: &state,
                registry: &registry,
                rects: &[],
                pane_graphics: &[],
                guide_rows,
                sidebar_popup: None,
            },
            |_| None,
            |_| Some(&snapshot),
            |_| None,
            &mut Vec::new(),
        );
        assert!(!surface.frame.cursor.visible);
        assert_eq!(
            (surface.frame.cursor.x, surface.frame.cursor.y),
            (size.cols, size.rows)
        );
    }

    #[test]
    fn omp_titles_strip_only_recognized_leading_harness_decoration() {
        let (mut pane, mut snapshot) = capture_fixture();
        pane.harness.as_mut().unwrap().kind = HarnessKind::Omp;
        for prefix in [
            "π: ", "π > ", "π ! ", "π : ", "π ⠋ ", "π ⠴ ", "π ◑ ", "π / ",
        ] {
            pane.title = format!("{prefix}Fix π > 日本語");
            assert_eq!(
                crate::metadata::pane_title(&pane, Some(&snapshot)),
                "Fix π > 日本語"
            );
            let (label, _) = sidebar_pane_label(&pane, Some(&snapshot), 80);
            assert!(label.contains("Fix π > 日本語"));
            assert!(!label.contains(pane.title.as_str()));
        }
        for title in ["π task", "π >task", "Task > name", "π", "Task"] {
            pane.title = title.into();
            assert_eq!(crate::metadata::pane_title(&pane, Some(&snapshot)), title);
        }
        pane.title = "π > Task".into();
        pane.harness.as_mut().unwrap().kind = HarnessKind::Claude;
        assert_eq!(
            crate::metadata::pane_title(&pane, Some(&snapshot)),
            "π > Task"
        );
        pane.harness.as_mut().unwrap().kind = HarnessKind::Omp;
        snapshot.program_identity.as_mut().unwrap().birth = "stale".into();
        assert_eq!(
            crate::metadata::pane_title(&pane, Some(&snapshot)),
            "π > Task"
        );
        assert_eq!(pane.title, "π > Task");
    }

    #[test]
    fn codex_sidebar_logo_keeps_its_spacer_and_requires_current_identity() {
        let (mut pane, mut snapshot) = capture_fixture();
        pane.harness.as_mut().unwrap().kind = HarnessKind::Codex;
        pane.title = "日本語".into();
        for width in 0..12 {
            let (label, _) = sidebar_pane_label(&pane, Some(&snapshot), width);
            assert!(unicode_width::UnicodeWidthStr::width(label.as_str()) <= width);
            assert_eq!(label.contains('\u{ec81}'), width >= 2);
            if width >= 2 {
                assert!(label.starts_with("\u{ec81} "));
            }
        }
        snapshot.program_identity.as_mut().unwrap().birth = "stale".into();
        assert!(
            !sidebar_pane_label(&pane, Some(&snapshot), 20)
                .0
                .contains('\u{ec81}')
        );
        pane.status = PaneStatus::Exited;
        assert!(!sidebar_pane_label(&pane, None, 20).0.contains('\u{ec81}'));
    }

    #[test]
    fn working_title_spans_follow_clipped_native_titles_and_current_semantics() {
        let (mut pane, mut snapshot) = capture_fixture();
        pane.title = "日本語 title with enough text to truncate well past the sidebar".into();
        pane.harness_status = Some(working_record(Some("claude")));
        let paint = |pane: &PaneInfo, snapshot: &PaneSnapshot, guide_rows: u16| {
            let registry = capture_registry(pane);
            let state = Controller::new(&registry);
            let mut surface = capture_surface();
            let context = FixtureChrome {
                size: surface.frame.size,
                state: &state,
                registry: &registry,
                rects: &[],
                pane_graphics: &[],
                guide_rows,
                sidebar_popup: None,
            };
            let tree = fixture_tree(&context, |_| None, |_| Some(snapshot), |_| None);
            let mut titles = Vec::new();
            tree_chrome(
                &mut surface,
                TreeChromeContext {
                    native: context.native(),
                    tree: &tree,
                    active: FIXTURE_OWNER,
                    popup: None,
                },
                &mut Vec::new(),
                &mut titles,
            );
            (surface, titles)
        };
        let (surface, titles) = paint(&pane, &snapshot, 0);
        assert_eq!(titles.len(), 1, "No workspace/window/detail spans");
        let title = titles[0].rect;
        let row = &surface.frame.rows[usize::from(title.y)].cells;
        let text = row[usize::from(title.x)..usize::from(title.x + title.width)]
            .iter()
            .map(|cell| cell.text.as_str())
            .collect::<String>();
        assert!(text.starts_with("日本語"));
        assert!(text.ends_with('…'), "Truncated title is visibly marked");
        assert!(
            text.len() < pane.title.len(),
            "Clipped title excludes padding/status"
        );
        assert!(!text.contains('\u{ec82}'), "Harness logo is static");
        assert!(!text.contains('\u{f0150}'), "Activity glyph is static");
        assert_eq!(row[usize::from(title.x - 1)].text, " ");
        assert!(title.x + title.width < screen_geometry(surface.frame.size, None).0.width);
        assert!(
            paint(&pane, &snapshot, surface.frame.size.rows)
                .1
                .is_empty()
        );
        for state in ["idle", "done", "blocked", "error", "unrecognized"] {
            pane.harness_status.as_mut().unwrap().state = state.into();
            assert!(paint(&pane, &snapshot, 0).1.is_empty(), "{state}");
        }
        pane.harness_status = Some(working_record(Some("codex")));
        assert!(paint(&pane, &snapshot, 0).1.is_empty(), "Wrong harness app");
        pane.harness_status = Some(working_record(Some("claude")));
        snapshot.program_identity.as_mut().unwrap().birth = "stale".into();
        assert!(paint(&pane, &snapshot, 0).1.is_empty(), "Stale identity");
        pane.status = PaneStatus::Exited;
        assert!(paint(&pane, &snapshot, 0).1.is_empty(), "Exited pane");
    }

    #[test]
    fn pane_activity_status_uses_the_full_sidebar_text_viewport() {
        let (mut pane, snapshot) = capture_fixture();
        pane.harness_status = Some(working_record(Some("claude")));
        let mut surface = capture_surface();
        let hits = capture_chrome(&mut surface, &pane, &snapshot);
        let row = hits
            .iter()
            .find_map(|(target, row)| {
                matches!(target, SidebarTarget::Pane { pane: id, .. } if id == "pane")
                    .then_some(*row)
            })
            .unwrap();
        let sidebar = screen_geometry(surface.frame.size, None).0;
        assert_eq!(
            surface.frame.rows[usize::from(row)].cells[usize::from(sidebar.width - 1)].text,
            "\u{f0150}"
        );
    }

    #[test]
    fn native_project_markers_keep_full_ink_while_branch_metadata_stays_muted() {
        let (mut pane, snapshot) = capture_fixture();
        let project = project_fixture();
        pane.project = Some(project);
        let registry = capture_registry(&pane);
        let state = Controller::new(&registry);
        let mut surface = capture_surface();
        let host = bkpr_tui_framework::ColorProbe::default();
        let mut theme = Theme::default();
        crate::appearance::update_theme(&mut theme, &host);
        let mut palette = ProjectPalette::default();
        palette.update(&host, 2);
        let size = surface.frame.size;
        let context = || FixtureChrome {
            sidebar_popup: None,
            size,
            state: &state,
            registry: &registry,
            rects: &[],
            pane_graphics: &[],
            guide_rows: 0,
        };
        let mut projects = Vec::new();
        paint_fixture(
            &mut surface,
            context(),
            |_| None,
            |_| Some(&snapshot),
            |_| None,
            &mut projects,
        );
        style_fixture(
            &mut surface,
            &theme,
            context(),
            |_| Some(&snapshot),
            &palette,
            &projects,
            &mut Vec::new(),
        );
        let pane_y = state
            .sidebar
            .rows
            .iter()
            .position(|row| matches!(row.kind, SidebarRowKind::Pane { .. }))
            .unwrap()
            + 2;
        let marker = surface.frame.rows[pane_y]
            .cells
            .iter()
            .find(|cell| matches!(cell.text.as_str(), "●" | "◌"))
            .unwrap();
        assert_eq!(
            if marker.style.inverse {
                marker.style.background_source
            } else {
                marker.style.foreground_source
            },
            bkpr_protocol::ColorSource::Palette(4)
        );
        assert!(!marker.style.faint);
        let detail_y = state
            .sidebar
            .rows
            .iter()
            .position(|row| matches!(row.kind, SidebarRowKind::Detail { .. }))
            .unwrap()
            + 2;
        let branch = &surface.frame.rows[detail_y].cells[6];
        let ink = if branch.style.inverse {
            branch.style.background_source
        } else {
            branch.style.foreground_source
        };
        assert_eq!(ink, theme.ink(Role::Muted, true));
    }

    #[test]
    fn refreshing_sidebar_preserves_cached_labels_counts_colors_and_hit_geometry() {
        let (mut pane, snapshot) = capture_fixture();
        let mut project = project_fixture();
        project.repository.as_mut().unwrap().committed = Some(ChangeSummary {
            files: 2,
            insertions: 13,
            deletions: 7,
            binary_files: 0,
        });
        pane.project = Some(project);
        for columns in [24, 48, 120] {
            let render = |pane: &PaneInfo| {
                let registry = capture_registry(pane);
                let state = Controller::new(&registry);
                let mut surface = UiSurface::new(Size {
                    cols: columns,
                    ..capture_surface().frame.size
                });
                let context = FixtureChrome {
                    sidebar_popup: None,
                    size: surface.frame.size,
                    state: &state,
                    registry: &registry,
                    rects: &[],
                    pane_graphics: &[],
                    guide_rows: 0,
                };
                let mut projects = Vec::new();
                let hits = paint_fixture(
                    &mut surface,
                    context,
                    |_| None,
                    |_| Some(&snapshot),
                    |_| None,
                    &mut projects,
                );
                let host = bkpr_tui_framework::ColorProbe::default();
                let mut theme = Theme::default();
                crate::appearance::update_theme(&mut theme, &host);
                let mut palette = ProjectPalette::default();
                palette.update(&host, 2);
                style_fixture(
                    &mut surface,
                    &theme,
                    context,
                    |_| Some(&snapshot),
                    &palette,
                    &projects,
                    &mut Vec::new(),
                );
                (surface, hits)
            };
            let (ready, ready_hits) = render(&pane);
            for state in [ProjectState::Loading, ProjectState::Error] {
                let mut stale = pane.clone();
                stale.project.as_mut().unwrap().state = state;
                let (stale, hits) = render(&stale);
                assert_eq!(ready_hits, hits);
                for (ready_row, stale_row) in ready.frame.rows.iter().zip(&stale.frame.rows) {
                    for (ready_cell, stale_cell) in ready_row.cells.iter().zip(&stale_row.cells) {
                        if ready_cell.text != "\u{f062c}" {
                            assert_eq!(ready_cell.text, stale_cell.text);
                            assert_eq!(ready_cell.style, stale_cell.style);
                        }
                    }
                }
            }
        }
        for width in 0..=40 {
            let ready = sidebar_branch(&pane, width);
            let mut stale = pane.clone();
            stale.project.as_mut().unwrap().state = ProjectState::Loading;
            let loading = sidebar_branch(&stale, width);
            assert!(unicode_width::UnicodeWidthStr::width(loading.as_str()) <= usize::from(width));
            assert_eq!(
                ready.chars().skip(1).collect::<String>(),
                loading.chars().skip(1).collect::<String>()
            );
        }
    }

    #[test]
    fn focused_native_pane_keeps_inverse_highlight_when_hover_background_is_unknown() {
        let (mut pane, snapshot) = capture_fixture();
        pane.project = Some(project_fixture());
        let registry = capture_registry(&pane);
        let mut state = Controller::new(&registry);
        let target = SidebarTarget::Pane {
            workspace: "work".into(),
            pane: pane.id.clone(),
        };
        state.sidebar.hover = Some(target.clone());
        let mut surface = capture_surface();
        let context = FixtureChrome {
            size: surface.frame.size,
            state: &state,
            registry: &registry,
            rects: &[],
            pane_graphics: &[],
            guide_rows: 0,
            sidebar_popup: Some((&target, ColorSource::Default)),
        };
        let mut projects = Vec::new();
        let hits = paint_fixture(
            &mut surface,
            context,
            |_| None,
            |_| Some(&snapshot),
            |_| None,
            &mut projects,
        );
        let mut theme = Theme::default();
        crate::appearance::update_theme(&mut theme, &bkpr_tui_framework::ColorProbe::default());
        style_fixture(
            &mut surface,
            &theme,
            context,
            |_| Some(&snapshot),
            &ProjectPalette::default(),
            &projects,
            &mut Vec::new(),
        );
        let row = hits.iter().find(|(hit, _)| hit == &target).unwrap().1;
        let sidebar = screen_geometry(surface.frame.size, state.sidebar.preferred_columns).0;
        assert!(
            [row, row + 1].into_iter().all(|row| {
                surface.frame.rows[usize::from(row)].cells[1..usize::from(sidebar.width)]
                    .iter()
                    .all(|cell| cell.style.inverse)
            }),
            "a default-color hover card must preserve both rows of the native inverse highlight"
        );
    }

    #[test]
    fn bright_guides_follow_visible_splits_and_skip_detached_panes() {
        let (mut pane, snapshot) = capture_fixture();
        pane.project = Some(project_fixture());
        let mut registry = capture_registry(&pane);
        let mut other = pane.clone();
        other.id = "other-pane".into();
        other.window_id = Some("other-window".into());
        registry.workspaces[0]
            .windows
            .push(window("other-window", Some(leaf(&other.id))));
        let mut sibling = pane.clone();
        sibling.id = "sibling".into();
        registry.panes.push(sibling);
        let mut visible_split = pane.clone();
        visible_split.id = "visible-split".into();
        registry.workspaces[0].windows[0].layout = Some(LayoutNode::Split {
            axis: Axis::Horizontal,
            ratio: 500,
            first: Box::new(leaf(&pane.id)),
            second: Box::new(leaf(&visible_split.id)),
        });
        registry.panes.push(visible_split);
        let mut other_sibling = other.clone();
        other_sibling.id = "other-sibling".into();
        registry.panes.push(other_sibling);
        registry.panes.push(other);
        let mut state = Controller::new(&registry);
        state.sidebar.cursor = Some(SidebarTarget::Pane {
            workspace: "work".into(),
            pane: "sibling".into(),
        });
        let mut surface = capture_surface();
        let host = bkpr_tui_framework::ColorProbe {
            truecolor: true,
            foreground: Some([220; 3]),
            background: Some([20; 3]),
            ..Default::default()
        };
        let mut theme = Theme::default();
        crate::appearance::update_theme(&mut theme, &host);
        let mut rects = Vec::new();
        super::layout_rects(
            registry.workspaces[0].windows[0].layout.as_ref(),
            Rect {
                x: 40,
                y: 0,
                width: 30,
                height: 10,
            },
            &mut rects,
        );
        let context = FixtureChrome {
            sidebar_popup: None,
            size: surface.frame.size,
            state: &state,
            registry: &registry,
            rects: &rects,
            pane_graphics: &[],
            guide_rows: 0,
        };
        let mut projects = Vec::new();
        paint_fixture(
            &mut surface,
            context,
            |_| None,
            |_| Some(&snapshot),
            |_| None,
            &mut projects,
        );
        style_fixture(
            &mut surface,
            &theme,
            context,
            |_| Some(&snapshot),
            &ProjectPalette::default(),
            &projects,
            &mut Vec::new(),
        );
        let row = |kind| {
            state
                .sidebar
                .rows
                .iter()
                .position(|row| row.kind == kind)
                .unwrap()
                + 2
        };
        let window_y = row(SidebarRowKind::Window {
            workspace: 0,
            index: 0,
            collapsed: false,
        });
        let detached_y = row(SidebarRowKind::Pane {
            index: 1,
            projected: false,
        });
        let split_y = row(SidebarRowKind::Pane {
            index: 2,
            projected: true,
        });
        let other_y = row(SidebarRowKind::Window {
            workspace: 0,
            index: 1,
            collapsed: false,
        });
        let pane_y = row(SidebarRowKind::Pane {
            index: 0,
            projected: true,
        });
        let detail_y = row(SidebarRowKind::Detail { index: 0 });
        let icon_x = surface.frame.rows[window_y]
            .cells
            .iter()
            .position(|cell| cell.text == "\u{e0cc}")
            .unwrap();
        let ink = |y: usize, x: usize| surface.frame.rows[y].cells[x].style.foreground_source;
        let bright = theme.ink(Role::Base, false);
        let muted = crate::appearance::inactive_tree_guide_ink(&theme);
        for y in [pane_y, detail_y] {
            assert_eq!(
                surface.frame.rows[y].cells[2].style.background_source,
                theme.background(Role::Base, true)
            );
        }
        assert_ne!(bright, muted);
        assert_eq!(ink(window_y, icon_x - 2), bright);
        assert_eq!(ink(pane_y, icon_x - 2), muted);
        assert_eq!(ink(detail_y, icon_x - 2), muted);
        assert_eq!(ink(pane_y, icon_x), bright);
        assert_eq!(ink(pane_y, icon_x + 1), bright);
        assert_eq!(ink(detached_y, icon_x), bright);
        assert_eq!(ink(detached_y, icon_x + 1), muted);
        assert_eq!(ink(split_y, icon_x + 1), bright);
        assert_eq!(ink(other_y, icon_x - 2), muted);
        assert_eq!(ink(window_y, icon_x), bright);
        assert_eq!(ink(other_y, icon_x), bright);
    }

    #[test]
    fn sidebar_hover_composes_semantic_inks_and_selection_wins() {
        let (mut pane, snapshot) = capture_fixture();
        pane.harness.as_mut().unwrap().kind = HarnessKind::Codex;
        pane.harness_status = Some(working_record(Some("codex")));
        pane.project = Some(project_fixture());
        pane.project
            .as_mut()
            .unwrap()
            .repository
            .as_mut()
            .unwrap()
            .committed = Some(ChangeSummary {
            insertions: 10,
            deletions: 4,
            ..ChangeSummary::default()
        });
        let mut registry = capture_registry(&pane);
        let mut native = pane.clone();
        native.id = "native-active".into();
        native.harness = None;
        native.harness_status = None;
        registry.workspaces[0].windows[0].layout = Some(LayoutNode::Split {
            axis: Axis::Horizontal,
            ratio: 500,
            first: Box::new(leaf(&pane.id)),
            second: Box::new(leaf(&native.id)),
        });
        let native_id = native.id.clone();
        registry.panes.push(native);
        let mut state = Controller::new(&registry);
        state.focused = Some(native_id);
        let target = SidebarTarget::Pane {
            workspace: "work".into(),
            pane: pane.id.clone(),
        };
        let mut surface = capture_surface();
        let size = surface.frame.size;
        let host = bkpr_tui_framework::ColorProbe {
            truecolor: true,
            foreground: Some([220; 3]),
            background: Some([20; 3]),
            ..Default::default()
        };
        let mut theme = Theme::default();
        crate::appearance::update_theme(&mut theme, &host);
        for (active, hovered) in [(false, false), (true, true), (false, true)] {
            state.sidebar.active = active;
            state.sidebar.cursor = Some(target.clone());
            state.sidebar.hover = hovered.then(|| target.clone());
            let context = || FixtureChrome {
                sidebar_popup: None,
                size,
                state: &state,
                registry: &registry,
                rects: &[],
                pane_graphics: &[],
                guide_rows: 0,
            };
            paint_fixture(
                &mut surface,
                context(),
                |_| None,
                |_| Some(&snapshot),
                |_| None,
                &mut Vec::new(),
            );
            style_fixture(
                &mut surface,
                &theme,
                context(),
                |_| Some(&snapshot),
                &Default::default(),
                &[],
                &mut Vec::new(),
            );
            let pane_y = state
                .sidebar
                .rows
                .iter()
                .position(|row| matches!(row.kind, SidebarRowKind::Pane { .. }))
                .unwrap()
                + 2;
            let cells = &surface.frame.rows[pane_y].cells;
            let logo = cells.iter().find(|cell| cell.text == "\u{ec81}").unwrap();
            assert_eq!(
                logo.style.foreground_source,
                theme.ink(Role::Success, active)
            );
            let status = cells.iter().find(|cell| cell.text == "\u{f0150}").unwrap();
            assert_eq!(
                status.style.foreground_source,
                theme.ink(Role::Warning, active)
            );
            let background = if active {
                theme.background(Role::Base, true)
            } else if hovered {
                theme.background(Role::Hover, false)
            } else {
                theme.background(Role::Base, false)
            };
            let separator = usize::from(
                screen_geometry(size, state.sidebar.preferred_columns)
                    .0
                    .width,
            );
            for y in [pane_y, pane_y + 1] {
                for x in [0, separator] {
                    assert_eq!(
                        surface.frame.rows[y].cells[x].style.background_source, background,
                        "the entire two-line item must share its highlight"
                    );
                }
            }
            assert_eq!(logo.style.background_source, background);
            let detail = &surface.frame.rows[pane_y + 1].cells;
            let added = detail.iter().find(|cell| cell.text == "+").unwrap();
            let removed = detail.iter().find(|cell| cell.text == "-").unwrap();
            assert_eq!(
                added.style.foreground_source,
                theme.ink(Role::Success, active)
            );
            assert_eq!(
                removed.style.foreground_source,
                theme.ink(Role::Error, active)
            );
            assert_eq!(added.style.background_source, background);
        }
    }
    #[test]
    fn sidebar_geometry_clamps_width_without_leaving_gaps_or_starving_native_cells() {
        for cols in 0..=120 {
            let size = Size {
                cols,
                rows: 30,
                cell_width: 9,
                cell_height: 18,
            };
            for preferred in [None, Some(0), Some(3), Some(19), Some(67), Some(u16::MAX)] {
                let (sidebar, native) = screen_geometry(size, preferred);
                assert_eq!((sidebar.x, sidebar.y, native.y), (0, 0, 0));
                assert_eq!((sidebar.height, native.height), (size.rows, size.rows));
                assert_eq!(native.x, sidebar.width);
                assert_eq!(sidebar.width + native.width, cols);
                if cols < 24 {
                    assert_eq!(sidebar.width, 0);
                } else if let Some(preferred) = preferred {
                    assert_eq!(sidebar.width, preferred.clamp(3, cols - 3));
                    assert!(native.width >= 3);
                } else {
                    assert_eq!(sidebar.width, 38.min(cols / 2));
                }
            }
        }
    }

    #[test]
    fn requested_sidebar_width_survives_clamping_and_temporary_hiding() {
        let mut sidebar = Sidebar::default();
        sidebar.preferred_columns = Some(67);
        for (cols, visible_width) in [(120, 67), (50, 47), (23, 0), (0, 0), (120, 67)] {
            let size = Size {
                cols,
                rows: 30,
                cell_width: 9,
                cell_height: 18,
            };
            let (visible, _) = screen_geometry(size, sidebar.preferred_columns);
            sidebar.viewport(sidebar_content_rows(visible, 0));
            assert_eq!(visible.width, visible_width);
            assert_eq!(sidebar.preferred_columns, Some(67));
        }
    }

    #[test]
    fn pane_body_reserves_all_chrome_edges_without_losing_tiny_content() {
        let outer = Rect {
            x: 24,
            y: 2,
            width: 9,
            height: 7,
        };
        let body = content(outer);
        assert!(body.width > 0 && body.height > 0);
        for (x, y) in [
            (body.x, body.y),
            (body.x + body.width - 1, body.y + body.height - 1),
        ] {
            assert!(outer.contains(x, y));
            assert!(x > outer.x && x < outer.x + outer.width - 1);
            assert!(y > outer.y && y < outer.y + outer.height - 1);
        }
        for width in 1..=3 {
            for height in 1..=3 {
                let tiny = content(Rect {
                    width,
                    height,
                    ..outer
                });
                assert!(tiny.width > 0 && tiny.height > 0);
                assert!(tiny.x + tiny.width <= outer.x + width);
                assert!(tiny.y + tiny.height <= outer.y + height);
            }
        }
    }
    #[test]
    fn sidebar_hit_rows_are_item_owned_and_do_not_cover_the_contextual_guide() {
        let (pane, snapshot) = capture_fixture();
        let mut surface = capture_surface();
        let hits = capture_chrome(&mut surface, &pane, &snapshot);
        let sidebar = screen_geometry(surface.frame.size, None).0;
        assert!(!hits.is_empty());
        for (target, y) in hits {
            assert!(
                y >= sidebar.y + 2
                    && usize::from(y - sidebar.y - 2) < sidebar_content_rows(sidebar, 0)
            );
            assert!(
                surface.frame.rows[y as usize].cells[..usize::from(sidebar.width)]
                    .iter()
                    .any(|cell| !cell.text.trim().is_empty())
            );
            assert!(matches!(
                target,
                SidebarTarget::Workspace(_) | SidebarTarget::Pane { .. }
            ));
        }
    }

    #[test]
    fn passive_guide_reservation_bounds_items_and_hits() {
        let registry = RegistrySnapshot {
            graphical_panes: Vec::new(),
            chat_panes: Vec::new(),
            revision: 1,
            workspaces: (0..20)
                .map(|index| Workspace {
                    id: format!("work-{index}"),
                    name: format!("Workspace {index}"),
                    revision: 1,
                    windows: Vec::new(),
                })
                .collect(),
            panes: Vec::new(),
        };
        let state = Controller::new(&registry);
        let size = Size {
            cols: 100,
            rows: 14,
            cell_width: 9,
            cell_height: 18,
        };
        let guide_rows = 6;
        let mut surface = UiSurface::new(size);
        let hits = paint_fixture(
            &mut surface,
            FixtureChrome {
                sidebar_popup: None,
                size,
                state: &state,
                registry: &registry,
                rects: &[],
                pane_graphics: &[],
                guide_rows,
            },
            |_| None,
            |_| None,
            |_| None,
            &mut Vec::new(),
        );
        let sidebar = screen_geometry(size, state.sidebar.preferred_columns).0;
        let guide_y = size.rows - guide_rows;
        assert!(!hits.is_empty());
        assert!(hits.iter().all(|(_, y)| *y < guide_y));
        for row in &surface.frame.rows[usize::from(guide_y)..] {
            assert!(
                row.cells[..usize::from(sidebar.width)]
                    .iter()
                    .all(|cell| cell.text.trim().is_empty())
            );
        }
        for reserved in 0..=size.rows + 2 {
            let rows = sidebar_content_rows(sidebar, reserved);
            assert!(rows + usize::from(reserved.min(size.rows)) <= usize::from(size.rows));
        }
    }
    fn project_fixture() -> ProjectSnapshot {
        ProjectSnapshot {
            ci: None,
            cwd: "/repo/linked/日本語".into(),
            state: ProjectState::Ready,
            repository: Some(RepositoryInfo {
                name: "repo".into(),
                root: "/repo/linked".into(),
                common_dir: "/repo/.git".into(),
                git_dir: "/repo/.git/worktrees/linked".into(),
                branch: Some("feature/日本語".into()),
                head_sha: Some("123456789abcdef".into()),
                staged: ChangeSummary {
                    files: 2,
                    insertions: 13,
                    deletions: 7,
                    binary_files: 1,
                },
                unstaged: ChangeSummary::default(),
                untracked_files: 3,
                base_ref: None,
                base_sha: None,
                committed: None,
            }),
            error: None,
        }
    }

    #[test]
    fn narrow_project_inspector_keeps_wrapped_details_accessible() {
        let (mut pane, _) = capture_fixture();
        pane.project = Some(project_fixture());
        let registry = capture_registry(&pane);
        let size = Size {
            cols: 23,
            rows: 10,
            cell_width: 9,
            cell_height: 18,
        };
        let mut surface = UiSurface::new(size);
        let mut form = Form::new(
            FormKind::ProjectDetails,
            String::new(),
            Some(pane.id.clone()),
        );
        let details = project_detail_lines(size, &form, &registry);
        let width = size.cols;
        for (index, detail) in details.iter().enumerate() {
            assert!(unicode_width::UnicodeWidthStr::width(detail.as_str()) <= width as usize);
            form.selection = index;
            let mut place = |_: &mut Frame,
                             _: bkpr_tui_framework::Rect,
                             _: bkpr_tui_framework::dialog::Face| false;
            crate::modal_form::paint(
                &mut surface,
                &Theme::default(),
                size,
                &mut form,
                &registry,
                true,
                &mut place,
            );
            assert!(painted_text(&surface).contains(detail));
            assert!(!surface.frame.cursor.visible);
        }
    }

    use super::*;
    fn leaf(id: &str) -> LayoutNode {
        LayoutNode::Leaf { pane_id: id.into() }
    }
    fn window(id: &str, layout: Option<LayoutNode>) -> Window {
        Window {
            id: id.into(),
            name: id.into(),
            revision: 1,
            layout,
        }
    }
    #[test]
    fn startup_prefers_live_projected_execution_and_keeps_explicit_history_selection() {
        let (mut stopped, _) = capture_fixture();
        stopped.id = "stopped".into();
        stopped.status = PaneStatus::Stopped;
        stopped.workspace_id = Some("history".into());
        stopped.window_id = Some("history-window".into());
        let mut live = stopped.clone();
        live.id = "live".into();
        live.status = PaneStatus::Running;
        live.workspace_id = Some("current".into());
        live.window_id = Some("current-window".into());
        let mut registry = RegistrySnapshot {
            graphical_panes: Vec::new(),
            chat_panes: Vec::new(),
            revision: 1,
            workspaces: vec![
                Workspace {
                    id: "history".into(),
                    name: "History".into(),
                    revision: 1,
                    windows: vec![window("history-window", Some(leaf("stopped")))],
                },
                Workspace {
                    id: "current".into(),
                    name: "Current".into(),
                    revision: 1,
                    windows: vec![window("current-window", Some(leaf("live")))],
                },
            ],
            panes: vec![stopped, live],
        };
        let mut state = Controller::new(&registry);
        assert_eq!(state.workspace.as_deref(), Some("current"));
        assert_eq!(state.focused.as_deref(), Some("live"));
        state.switch("history".into(), &registry);
        state.reconcile(&registry);
        assert_eq!(state.workspace.as_deref(), Some("history"));
        assert_eq!(state.focused.as_deref(), Some("stopped"));

        // Registry ownership alone is not a usable projection.
        registry.workspaces[1].windows[0].layout = None;
        let state = Controller::new(&registry);
        assert_eq!(state.workspace.as_deref(), Some("history"));
        assert_eq!(state.focused.as_deref(), Some("stopped"));
    }

    fn selection_registry() -> RegistrySnapshot {
        let (base, _) = capture_fixture();
        let pane = |id: &str, workspace: &str, window: &str, status| {
            let mut pane = base.clone();
            pane.id = id.into();
            pane.workspace_id = Some(workspace.into());
            pane.window_id = Some(window.into());
            pane.status = status;
            pane
        };
        RegistrySnapshot {
            graphical_panes: Vec::new(),
            chat_panes: Vec::new(),
            revision: 1,
            workspaces: vec![
                Workspace {
                    id: "work".into(),
                    name: "Work".into(),
                    revision: 10,
                    windows: vec![
                        window(
                            "first",
                            Some(split_leaf(
                                Some(leaf("a")),
                                "a",
                                leaf("b"),
                                Axis::Horizontal,
                            )),
                        ),
                        window("history", Some(leaf("old"))),
                        window("second", Some(leaf("c"))),
                    ],
                },
                Workspace {
                    id: "other".into(),
                    name: "Other".into(),
                    revision: 1,
                    windows: vec![window("third", Some(leaf("d")))],
                },
            ],
            panes: vec![
                pane("a", "work", "first", PaneStatus::Running),
                pane("b", "work", "first", PaneStatus::Stopped),
                pane("old", "work", "history", PaneStatus::Stopped),
                pane("c", "work", "second", PaneStatus::Running),
                pane("d", "other", "third", PaneStatus::Running),
            ],
        }
    }

    #[test]
    fn clients_remember_windows_per_workspace_and_focus_per_window_independently() {
        let mut registry = selection_registry();
        let mut state = Controller::new(&registry);
        let other_client = Controller::new(&registry);
        state.focus("b".into());
        state.switch_window("second".into(), &registry);
        assert_eq!(state.focused.as_deref(), Some("c"));
        state.switch("other".into(), &registry);
        state.switch("work".into(), &registry);
        assert_eq!(state.window.as_deref(), Some("second"));
        assert_eq!(state.focused.as_deref(), Some("c"));
        state.switch_window("first".into(), &registry);
        assert_eq!(state.focused.as_deref(), Some("b"));
        registry.workspaces[0].windows.reverse();
        registry.revision += 1;
        state.reconcile(&registry);
        assert_eq!(state.window.as_deref(), Some("first"));
        assert_eq!(state.focused.as_deref(), Some("b"));
        assert_eq!(other_client.window.as_deref(), Some("first"));
        assert_eq!(other_client.focused.as_deref(), Some("a"));
        state.switch_window("third".into(), &registry);
        assert_eq!(state.window.as_deref(), Some("first"));
    }

    #[test]
    fn graphical_leaf_can_receive_focus_without_moving_another_clients_focus() {
        let mut registry = selection_registry();
        let mut state = Controller::new(&registry);
        let other_client = Controller::new(&registry);
        let pane_id = "display";
        let first = &mut registry.workspaces[0].windows[0];
        let display = LayoutNode::Graphical {
            pane_id: pane_id.into(),
        };
        first.layout = Some(LayoutNode::Split {
            axis: Axis::Horizontal,
            ratio: 500,
            first: Box::new(leaf("a")),
            second: Box::new(display.clone()),
        });
        registry
            .graphical_panes
            .push(bkpr_protocol::GraphicalPaneInfo {
                id: pane_id.into(),
                workspace_id: registry.workspaces[0].id.clone(),
                window_id: registry.workspaces[0].windows[0].id.clone(),
                title: "Display".into(),
                source: bkpr_protocol::GraphicalSourceIdentity {
                    id: "external".into(),
                    generation: 1,
                },
                managed: false,
            });
        state.reconcile(&registry);
        state.cycle_pane(&registry);
        assert_eq!(state.focused.as_deref(), Some(pane_id));
        assert_eq!(other_client.focused.as_deref(), Some("a"));

        let layout = registry.workspaces[0].windows[0].layout.as_mut().unwrap();
        exchange_leaves(layout, "a", pane_id);
        let LayoutNode::Split { first, second, .. } = layout else {
            panic!("split lost");
        };
        assert_eq!(**first, display);
        assert_eq!(**second, leaf("a"));
        state.reconcile(&registry);
        assert_eq!(state.focused.as_deref(), Some(pane_id));
    }

    #[test]
    fn closure_reconciliation_keeps_valid_selection_then_prefers_a_live_window() {
        let mut registry = selection_registry();
        let mut state = Controller::new(&registry);
        state.focus("b".into());
        registry.workspaces[0].windows[0].layout = Some(leaf("a"));
        registry.panes.retain(|pane| pane.id != "b");
        registry.revision += 1;
        state.reconcile(&registry);
        assert_eq!(state.window.as_deref(), Some("first"));
        assert_eq!(state.focused.as_deref(), Some("a"));
        registry.workspaces[0].windows.remove(0);
        registry.panes.retain(|pane| pane.id != "a");
        registry.revision += 1;
        state.reconcile(&registry);
        assert_eq!(state.window.as_deref(), Some("second"));
        assert_eq!(state.focused.as_deref(), Some("c"));
        state.switch_window("history".into(), &registry);
        state.reconcile(&registry);
        assert_eq!(state.window.as_deref(), Some("history"));
        assert_eq!(state.focused.as_deref(), Some("old"));
        registry.workspaces.remove(0);
        registry
            .panes
            .retain(|pane| pane.workspace_id.as_deref() == Some("other"));
        registry.revision += 1;
        state.reconcile(&registry);
        assert_eq!(state.workspace.as_deref(), Some("other"));
        assert_eq!(state.window.as_deref(), Some("third"));
        assert_eq!(state.focused.as_deref(), Some("d"));
        registry.workspaces.clear();
        registry.panes.clear();
        registry.revision += 1;
        state.reconcile(&registry);
        assert!(state.workspace.is_none() && state.window.is_none() && state.focused.is_none());
    }

    #[test]
    fn captured_window_form_identity_survives_local_selection_and_registry_reorder() {
        let mut registry = selection_registry();
        let mut state = Controller::new(&registry);
        state.switch_window("second".into(), &registry);
        state.open(FormKind::RenameWindow, "Captured name".into());
        let target = SidebarTarget::Window {
            workspace: "work".into(),
            window: "second".into(),
        };
        state.form.as_mut().unwrap().target = Some((target.clone(), 23));
        state.switch_window("first".into(), &registry);
        registry.workspaces.reverse();
        registry.revision += 1;
        state.reconcile(&registry);
        let form = state.form.as_ref().unwrap();
        assert_eq!(form.target, Some((target, 23)));
        assert_eq!(form.fields.primary.value, "Captured name");
        assert_eq!(state.window.as_deref(), Some("first"));
        state.cancel();
        state.reconcile(&registry);
        assert_eq!(state.window.as_deref(), Some("first"));
        assert_eq!(state.focused.as_deref(), Some("a"));
    }

    #[test]
    fn exchanging_nested_panes_preserves_split_geometry_and_unrelated_projection() {
        let mut layout = LayoutNode::Split {
            axis: Axis::Horizontal,
            ratio: 650,
            first: Box::new(LayoutNode::Split {
                axis: Axis::Vertical,
                ratio: 300,
                first: Box::new(leaf("a")),
                second: Box::new(leaf("b")),
            }),
            second: Box::new(leaf("c")),
        };
        let original = layout.clone();
        let area = Rect {
            x: 5,
            y: 2,
            width: 100,
            height: 40,
        };
        let mut before = Vec::new();
        layout_rects(Some(&layout), area, &mut before);
        exchange_leaves(&mut layout, "a", "c");
        let mut after = Vec::new();
        layout_rects(Some(&layout), area, &mut after);
        assert_eq!(
            after,
            vec![
                ("c".into(), before[0].1),
                ("b".into(), before[1].1),
                ("a".into(), before[2].1),
            ]
        );
        exchange_leaves(&mut layout, "c", "a");
        assert_eq!(layout, original);
    }

    #[test]
    fn remove_layout_never_describes_termination() {
        let tree = Some(split_leaf(
            Some(leaf("a")),
            "a",
            leaf("b"),
            Axis::Horizontal,
        ));
        assert_eq!(remove_leaf(tree, "a"), Some(leaf("b")));
    }
    #[test]
    fn modal_cancel_restores_focus() {
        let registry = RegistrySnapshot {
            graphical_panes: Vec::new(),
            chat_panes: Vec::new(),
            revision: 0,
            workspaces: Vec::new(),
            panes: Vec::new(),
        };
        let mut state = Controller::new(&registry);
        state.focused = Some("pane".into());
        state.open(FormKind::RenamePane, "old".into());
        state.focused = None;
        state.cancel();
        assert_eq!(state.focused.as_deref(), Some("pane"));
    }
    #[test]
    fn sidebar_omits_closed_records_but_keeps_faults_and_explicit_history_projections() {
        let panes = [
            ("closed", "Closed shell", PaneStatus::Exited),
            ("live", "Live shell", PaneStatus::Running),
            ("fault", "Faulted shell", PaneStatus::Stopped),
            ("history", "Retained scene", PaneStatus::Exited),
        ]
        .into_iter()
        .map(|(id, title, status)| PaneInfo {
            id: id.into(),
            workspace_id: Some("work".into()),
            window_id: Some("work-window".into()),
            title: title.into(),
            status,
            exit_code: None,
            cwd: "/".into(),
            foreground_cwd: None,
            harness: None,
            harness_status: None,
            project: None,
            home: "/".into(),
            isolated_environment: true,
            harness_status_changed_at_ms: None,
        })
        .collect();
        let registry = RegistrySnapshot {
            graphical_panes: Vec::new(),
            chat_panes: Vec::new(),
            revision: 1,
            workspaces: vec![Workspace {
                id: "work".into(),
                name: "Work".into(),
                revision: 1,
                windows: vec![window("work-window", Some(leaf("history")))],
            }],
            panes,
        };
        let size = Size {
            cols: 100,
            rows: 24,
            cell_width: 9,
            cell_height: 18,
        };
        let mut surface = UiSurface::new(size);
        let hit = paint_fixture(
            &mut surface,
            FixtureChrome {
                sidebar_popup: None,
                size,
                state: &Controller::new(&registry),
                registry: &registry,
                rects: &[],
                pane_graphics: &[],
                guide_rows: 0,
            },
            |_| None,
            |_| None,
            |_| None,
            &mut Vec::new(),
        );
        assert!(!hit.iter().any(
            |(target, _)| matches!(target, SidebarTarget::Pane { pane, .. } if pane == "closed")
        ));
        for expected in ["live", "fault", "history"] {
            assert!(hit.iter().any(
                |(target, _)| matches!(target, SidebarTarget::Pane { pane, .. } if pane == expected)
            ));
        }
    }
    fn capture_fixture() -> (PaneInfo, PaneSnapshot) {
        let pane = PaneInfo {
            id: "pane".into(),
            workspace_id: Some("work".into()),
            window_id: Some("work-window".into()),
            title: "Design notes".into(),
            status: PaneStatus::Running,
            exit_code: None,
            cwd: "/initial".into(),
            foreground_cwd: Some("/current/project".into()),
            harness: Some(HarnessInfo {
                kind: HarnessKind::Claude,
                pid: 41,
                birth: "100".into(),
                cwd: "/current/project".into(),
                managed: None,
                launch_selector: None,
                durable_integration: Some(false),
                integration_resolved: true,
            }),
            harness_status: None,
            project: None,
            home: "/home/fixture".into(),
            isolated_environment: true,
            harness_status_changed_at_ms: None,
        };
        let snapshot = PaneSnapshot {
            pane_id: pane.id.clone(),
            pid: Some(40),
            revision: 1,
            snapshot_revision: 1,
            frame: None,
            image_refs: Vec::new(),
            resource_protocol: 1,
            writer: None,
            lifecycle: "running".into(),
            exit_code: None,
            error: None,
            program_status: Vec::new(),
            program_identity: Some(ProcessIdentity {
                pid: 41,
                birth: "100".into(),
            }),
            events: Vec::new(),
            event_sequence: 0,
            size_owner: None,
            lease_generation: 0,
            color_overrides: None,
            views: Vec::new(),
            clipboard: None,
            selection: None,
            search: None,
            clipboard_pending: false,
            capabilities: PaneCapabilities {
                sixel: false,
                normalized_frames: true,
                native_mouse_reporting: true,
                clipboard_timeout_ms: 5000,
                view_timeout_ms: 5000,
                poll_wait_max_ms: 1000,
                row_deltas: true,
                scene_encodings: vec!["planus_v1".into()],
            },
        };
        (pane, snapshot)
    }

    fn capture_registry(pane: &PaneInfo) -> RegistrySnapshot {
        RegistrySnapshot {
            graphical_panes: Vec::new(),
            chat_panes: Vec::new(),
            revision: 1,
            workspaces: vec![Workspace {
                id: "work".into(),
                name: "User workspace".into(),
                revision: 1,
                windows: vec![window("work-window", Some(leaf(&pane.id)))],
            }],
            panes: vec![pane.clone()],
        }
    }

    fn capture_surface() -> UiSurface {
        UiSurface::new(Size {
            cols: 120,
            rows: 36,
            cell_width: 9,
            cell_height: 18,
        })
    }

    fn painted_text(surface: &UiSurface) -> String {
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

    fn capture_chrome(
        surface: &mut UiSurface,
        pane: &PaneInfo,
        snapshot: &PaneSnapshot,
    ) -> Vec<(SidebarTarget, u16)> {
        let registry = capture_registry(pane);
        let state = Controller::new(&registry);
        let size = surface.frame.size;
        let (_, rect) = screen_geometry(size, state.sidebar.preferred_columns);
        paint_fixture(
            surface,
            FixtureChrome {
                sidebar_popup: None,
                size,
                state: &state,
                registry: &registry,
                rects: &[(pane.id.clone(), rect)],
                pane_graphics: &[],
                guide_rows: 0,
            },
            |_| None,
            |_| Some(snapshot),
            |_| None,
            &mut Vec::new(),
        )
    }

    #[test]
    fn retained_chrome_matches_fresh_projection_after_layout_change() {
        let (first, _) = capture_fixture();
        let mut second = first.clone();
        second.id = "second".into();
        second.title = "Second shell".into();
        for axis in [Axis::Horizontal, Axis::Vertical] {
            let mut registry = capture_registry(&first);
            registry.panes.push(second.clone());
            registry.workspaces[0].windows[0].layout = Some(split_leaf(
                Some(leaf(&first.id)),
                &first.id,
                leaf(&second.id),
                axis,
            ));
            let state = Controller::new(&registry);
            let mut surface = capture_surface();
            let size = surface.frame.size;
            let (_, area) = screen_geometry(size, state.sidebar.preferred_columns);
            let mut rects = Vec::new();
            layout_rects(
                registry.workspaces[0].windows[0].layout.as_ref(),
                area,
                &mut rects,
            );
            paint_fixture(
                &mut surface,
                FixtureChrome {
                    sidebar_popup: None,
                    size,
                    state: &state,
                    registry: &registry,
                    rects: &rects,
                    pane_graphics: &[],
                    guide_rows: 0,
                },
                |_| None,
                |_| None,
                |_| None,
                &mut Vec::new(),
            );
            let LayoutNode::Split { ratio, .. } =
                registry.workspaces[0].windows[0].layout.as_mut().unwrap()
            else {
                unreachable!()
            };
            *ratio = 399;
            rects.clear();
            layout_rects(
                registry.workspaces[0].windows[0].layout.as_ref(),
                area,
                &mut rects,
            );
            paint_fixture(
                &mut surface,
                FixtureChrome {
                    sidebar_popup: None,
                    size,
                    state: &state,
                    registry: &registry,
                    rects: &rects,
                    pane_graphics: &[],
                    guide_rows: 0,
                },
                |_| None,
                |_| None,
                |_| None,
                &mut Vec::new(),
            );
            let mut fresh = capture_surface();
            paint_fixture(
                &mut fresh,
                FixtureChrome {
                    sidebar_popup: None,
                    size,
                    state: &state,
                    registry: &registry,
                    rects: &rects,
                    pane_graphics: &[],
                    guide_rows: 0,
                },
                |_| None,
                |_| None,
                |_| None,
                &mut Vec::new(),
            );
            assert_eq!(
                surface.frame, fresh.frame,
                "retained chrome left obsolete geometry"
            );
        }
    }

    #[test]
    fn sidebar_separator_uses_sidebar_background_in_rich_and_plain_modes() {
        let (pane, _) = capture_fixture();
        let registry = capture_registry(&pane);
        let state = Controller::new(&registry);
        let mut surface = capture_surface();
        let size = surface.frame.size;
        let area = screen_geometry(size, state.sidebar.preferred_columns).1;
        let rects = [(pane.id.clone(), area)];
        let ready = [area];
        let host = bkpr_tui_framework::ColorProbe {
            truecolor: true,
            foreground: Some([220; 3]),
            background: Some([20; 3]),
            ..Default::default()
        };
        let mut theme = Theme::default();
        crate::appearance::update_theme(&mut theme, &host);
        for pane_graphics in [&ready[..], &[][..]] {
            style_fixture(
                &mut surface,
                &theme,
                FixtureChrome {
                    sidebar_popup: None,
                    size,
                    state: &state,
                    registry: &registry,
                    rects: &rects,
                    pane_graphics,
                    guide_rows: 0,
                },
                |_| None,
                &ProjectPalette::default(),
                &[],
                &mut Vec::new(),
            );
            let y = usize::from(area.y + 1);
            assert_ne!(
                theme.background(Role::Base, false),
                theme.background(Role::Panel, false)
            );
            assert_eq!(
                surface.frame.rows[y].cells[usize::from(area.x)]
                    .style
                    .background_source,
                theme.background(Role::Base, false)
            );
            assert_eq!(
                surface.frame.rows[y].cells[usize::from(area.x + 1)]
                    .style
                    .background_source,
                theme.background(Role::Panel, false)
            );
        }
    }

    #[test]
    fn shared_frames_hide_text_when_ready_and_restore_uncaptioned_borders() {
        let (first, _) = capture_fixture();
        let mut second = first.clone();
        second.id = "second".into();
        second.title = "Second 界 shell".into();
        for axis in [Axis::Horizontal, Axis::Vertical] {
            let mut registry = capture_registry(&first);
            registry.panes.push(second.clone());
            registry.workspaces[0].windows[0].layout = Some(split_leaf(
                Some(leaf(&first.id)),
                &first.id,
                leaf(&second.id),
                axis,
            ));
            let state = Controller::new(&registry);
            let mut surface = capture_surface();
            let size = surface.frame.size;
            let area = screen_geometry(size, state.sidebar.preferred_columns).1;
            let mut rects = Vec::new();
            layout_rects(
                registry.workspaces[0].windows[0].layout.as_ref(),
                area,
                &mut rects,
            );
            let ready: Vec<_> = rects.iter().map(|(_, rect)| *rect).collect();
            let paint = |surface: &mut UiSurface, pane_graphics: &[Rect]| {
                paint_fixture(
                    surface,
                    FixtureChrome {
                        sidebar_popup: None,
                        size,
                        state: &state,
                        registry: &registry,
                        rects: &rects,
                        pane_graphics,
                        guide_rows: 0,
                    },
                    |_| None,
                    |_| None,
                    |_| None,
                    &mut Vec::new(),
                );
            };
            paint(&mut surface, &[]);
            let plain = surface.frame.clone();
            for rect in &ready {
                let top = &surface.frame.rows[usize::from(rect.y)].cells;
                assert!(
                    top[usize::from(rect.x + 1)..usize::from(rect.x + rect.width - 1)]
                        .iter()
                        .all(|cell| cell.text == "─")
                );
            }
            paint(&mut surface, &ready);
            for rect in &ready {
                for y in rect.y..rect.y + rect.height {
                    for x in rect.x..rect.x + rect.width {
                        if x == rect.x
                            || x == rect.x + rect.width - 1
                            || y == rect.y
                            || y == rect.y + rect.height - 1
                        {
                            assert_eq!(surface.frame.rows[y as usize].cells[x as usize].text, " ");
                        }
                    }
                }
            }
            paint(&mut surface, &[]);
            assert_eq!(
                surface.frame, plain,
                "capability loss must restore the complete plain borders"
            );
        }
    }

    #[test]
    fn presentation_separates_recognition_managed_binding_and_capture_failure() {
        let (mut pane, snapshot) = capture_fixture();
        let mut surface = capture_surface();
        capture_chrome(&mut surface, &pane, &snapshot);
        let text = painted_text(&surface);
        assert!(text.contains("Design notes") && text.contains("User workspace"));
        assert!(!text.contains("working") && !text.contains("[live]"));

        pane.harness.as_mut().unwrap().managed = Some(ManagedHarness {
            model: None,
            first_prompt_submitted_at_ms: None,
            launch_id: "launch-1".into(),
            conversation: None,
            error: None,
        });
        pane.harness
            .as_mut()
            .unwrap()
            .managed
            .as_mut()
            .unwrap()
            .conversation = Some(NativeConversation {
            id: "native-conversation-EXACT".into(),
            source: ConversationSource::ClaudeHook,
            generation: 1,
        });
        capture_chrome(&mut surface, &pane, &snapshot);
        let text = painted_text(&surface);
        assert!(text.contains("Design notes") && !text.contains("working"));

        pane.harness
            .as_mut()
            .unwrap()
            .managed
            .as_mut()
            .unwrap()
            .error = Some("native hook rejected capture".into());
        capture_chrome(&mut surface, &pane, &snapshot);
        assert!(!painted_text(&surface).contains("working"));
    }

    fn working_record(app: Option<&str>) -> ProgramStatus {
        ProgramStatus {
            state: "working".into(),
            kind: None,
            app: app.map(str::to_owned),
            message: None,
            id: String::new(),
            title: "Not a pane name".into(),
            progress: Some(50),
        }
    }

    #[test]
    fn only_current_recognized_harness_osc_records_supply_semantic_status() {
        let (mut pane, snapshot) = capture_fixture();
        let mut surface = capture_surface();
        capture_chrome(&mut surface, &pane, &snapshot);
        let without_status = surface.frame.clone();
        for app in [Some("claude-code"), None] {
            pane.harness_status = Some(working_record(app));
            capture_chrome(&mut surface, &pane, &snapshot);
            assert_ne!(surface.frame, without_status);
        }
        for app in [Some("nvim"), Some("omp")] {
            pane.harness_status = Some(working_record(app));
            capture_chrome(&mut surface, &pane, &snapshot);
            assert_eq!(surface.frame, without_status);
        }
        pane.harness_status = Some(working_record(None));
        pane.harness_status.as_mut().unwrap().id = "nested-program".into();
        capture_chrome(&mut surface, &pane, &snapshot);
        assert_eq!(surface.frame, without_status);

        pane.harness = None;
        pane.title = "Claude named ordinary shell".into();
        pane.harness_status = Some(working_record(Some("claude")));
        capture_chrome(&mut surface, &pane, &snapshot);
        let text = painted_text(&surface);
        assert!(text.contains("Claude named ordinary shell"));
        assert!(!text.contains("working") && !text.contains("recognized"));
        assert!(!text.contains("Not a pane name"));
    }

    #[test]
    fn hidden_harness_status_updates_without_attaching_a_terminal_view() {
        let (mut pane, _) = capture_fixture();
        pane.harness_status = Some(working_record(Some("claude")));
        let mut registry = capture_registry(&pane);
        registry.workspaces[0].windows[0].layout = None;
        let state = Controller::new(&registry);
        let mut surface = capture_surface();
        let size = surface.frame.size;
        let hits = paint_fixture(
            &mut surface,
            FixtureChrome {
                sidebar_popup: None,
                size,
                state: &state,
                registry: &registry,
                rects: &[],
                pane_graphics: &[],
                guide_rows: 0,
            },
            |_| None,
            |_| None,
            |_| None,
            &mut Vec::new(),
        );
        assert!(hits.iter().any(
            |(target, _)| matches!(target, SidebarTarget::Pane { pane, .. } if pane == "pane")
        ));
        let working_frame = surface.frame.clone();

        registry.panes[0].harness_status = None;
        paint_fixture(
            &mut surface,
            FixtureChrome {
                sidebar_popup: None,
                size,
                state: &state,
                registry: &registry,
                rects: &[],
                pane_graphics: &[],
                guide_rows: 0,
            },
            |_| None,
            |_| None,
            |_| None,
            &mut Vec::new(),
        );
        assert_ne!(surface.frame, working_frame);
    }

    #[test]
    fn replacement_and_completed_execution_clear_previous_status_and_conversation() {
        let (mut pane, mut snapshot) = capture_fixture();
        pane.harness.as_mut().unwrap().managed = Some(ManagedHarness {
            model: None,
            first_prompt_submitted_at_ms: None,
            launch_id: "launch-1".into(),
            conversation: Some(NativeConversation {
                id: "previous-native-conversation".into(),
                source: ConversationSource::ClaudeHook,
                generation: 1,
            }),
            error: None,
        });
        pane.harness_status = Some(working_record(Some("claude")));
        let mut surface = capture_surface();

        let replacement = pane.harness.as_mut().unwrap();
        replacement.pid = 42; // Same birth tick is not the same process.
        replacement.managed = Some(ManagedHarness {
            model: None,
            first_prompt_submitted_at_ms: None,
            launch_id: "launch-2".into(),
            conversation: None,
            error: None,
        });

        snapshot.program_identity = Some(ProcessIdentity {
            pid: 42,
            birth: "100".into(),
        });
        capture_chrome(&mut surface, &pane, &snapshot);
        let working_frame = surface.frame.clone();
        pane.harness.as_mut().unwrap().birth = "200".into();
        capture_chrome(&mut surface, &pane, &snapshot);
        assert_ne!(surface.frame, working_frame);

        for lifecycle in ["exited", "terminated"] {
            snapshot.lifecycle = lifecycle.into();
            assert!(recognized_harness(&pane, Some(&snapshot)).is_none());
        }
        snapshot.lifecycle = "running".into();
        pane.harness = None;
        assert!(recognized_harness(&pane, Some(&snapshot)).is_none());
    }

    #[test]
    fn metadata_popover_retires_harness_on_snapshot_identity_change_without_registry_change() {
        let (pane, mut snapshot) = capture_fixture();
        let registry = capture_registry(&pane);
        let size = capture_surface().frame.size;
        let state = Controller::new(&registry);
        let context = FixtureChrome {
            size,
            state: &state,
            registry: &registry,
            rects: &[],
            pane_graphics: &[],
            guide_rows: 0,
            sidebar_popup: None,
        };
        for target in [
            SidebarTarget::Pane {
                workspace: "work".into(),
                pane: pane.id.clone(),
            },
            SidebarTarget::Workspace("work".into()),
            SidebarTarget::Window {
                workspace: "work".into(),
                window: "work-window".into(),
            },
        ] {
            let target = crate::tree::Target {
                owner: FIXTURE_OWNER,
                node: crate::tree::Node::Native(target),
            };
            snapshot.program_identity = Some(ProcessIdentity {
                pid: 41,
                birth: "100".into(),
            });
            let mut popover = crate::popover::Popover::new(size);
            let tree = fixture_tree(&context, |_| None, |_| Some(&snapshot), |_| None);
            popover
                .paint_tree(&tree, Some(&target), 2..3, 24, size)
                .unwrap();
            let recognized = painted_text(&popover.surface);
            assert!(
                recognized.contains('\u{ec82}'),
                "recognized harness artwork must be presented"
            );
            assert!(recognized.contains(&pane.title));
            snapshot.program_identity = None;
            let tree = fixture_tree(&context, |_| None, |_| Some(&snapshot), |_| None);
            popover
                .paint_tree(&tree, Some(&target), 2..3, 24, size)
                .unwrap();
            let retired = painted_text(&popover.surface);
            assert!(
                !retired.contains('\u{ec82}'),
                "retired identity cannot retain harness artwork"
            );
            assert!(
                retired.contains(&pane.title),
                "terminal identity must remain present"
            );
            assert_ne!(recognized, retired);
        }
    }
    #[test]
    fn finder_reindexes_harness_facts_on_held_identity_change_without_registry_change() {
        let (mut pane, mut snapshot) = capture_fixture();
        pane.harness_status = Some(working_record(Some("claude")));
        let registry = capture_registry(&pane);
        let projects = crate::project_colors::ProjectSlots::default();
        let mut finder =
            crate::finder::Finder::new(&registry, None, &projects, |_| Some(&snapshot));
        finder.paste("harness:claude status:working");
        assert_eq!(finder.selected_target().unwrap().pane_id, pane.id);
        snapshot.program_identity = None;
        finder.update_registry(&registry, &projects, |_| Some(&snapshot));
        assert!(finder.selected_target().is_none());
        snapshot.program_identity = Some(ProcessIdentity {
            pid: 41,
            birth: "100".into(),
        });
        finder.update_registry(&registry, &projects, |_| Some(&snapshot));
        assert_eq!(finder.selected_target().unwrap().pane_id, pane.id);
    }

    #[test]
    fn newer_pane_identity_cannot_keep_an_old_registry_conversation_visible() {
        let (pane, mut snapshot) = capture_fixture();
        let mut pane = pane;
        pane.harness.as_mut().unwrap().managed = Some(ManagedHarness {
            model: None,
            first_prompt_submitted_at_ms: None,
            launch_id: "previous-launch".into(),
            conversation: Some(NativeConversation {
                id: "previous-conversation".into(),
                source: ConversationSource::ClaudeHook,
                generation: 1,
            }),
            error: None,
        });
        pane.harness_status = Some(working_record(Some("claude")));
        let mut surface = capture_surface();

        // Pane-stream-first return to shell, replacement at the same birth
        // tick, and PID reuse must all retire the old registry association.
        for identity in [
            None,
            Some(ProcessIdentity {
                pid: 42,
                birth: "100".into(),
            }),
            Some(ProcessIdentity {
                pid: 41,
                birth: "200".into(),
            }),
        ] {
            snapshot.program_identity = identity;
            capture_chrome(&mut surface, &pane, &snapshot);
            let text = painted_text(&surface);
            assert!(!text.contains("Claude") && !text.contains("[claude"));
            assert!(!text.contains("bound") && !text.contains("working"));
            assert!(text.contains("Design notes") && text.contains("User workspace"));
        }
    }

    #[test]
    fn narrow_capture_chrome_keeps_geometry_hit_targets_and_passive_cursor() {
        let (mut pane, snapshot) = capture_fixture();
        pane.title = "界界界 user title".into();
        pane.harness.as_mut().unwrap().managed = Some(ManagedHarness {
            model: None,
            first_prompt_submitted_at_ms: None,
            launch_id: "launch".into(),
            conversation: Some(NativeConversation {
                id: "native-conversation-that-wraps-without-overflow".into(),
                source: ConversationSource::ClaudeHook,
                generation: 1,
            }),
            error: None,
        });
        let size = Size {
            cols: 33,
            rows: 12,
            cell_width: 9,
            cell_height: 18,
        };
        let mut surface = UiSurface::new(size);
        let hits = capture_chrome(&mut surface, &pane, &snapshot);
        assert!(hits.iter().any(
            |(target, _)| matches!(target, SidebarTarget::Pane { pane, .. } if pane == "pane")
        ));
        assert!(!surface.frame.cursor.visible);
        let unchanged = surface.frame.clone();
        capture_chrome(&mut surface, &pane, &snapshot);
        assert_eq!(
            serde_json::to_value(&surface.frame).unwrap(),
            serde_json::to_value(unchanged).unwrap()
        );
        pane.harness_status = Some(working_record(Some("claude")));
        let next_hits = capture_chrome(&mut surface, &pane, &snapshot);
        assert_eq!(
            hits.iter().map(|(_, y)| y).collect::<Vec<_>>(),
            next_hits.iter().map(|(_, y)| y).collect::<Vec<_>>()
        );
    }
    #[test]
    fn popup_highlight_clears_guides_and_shares_one_background_then_restores() {
        let (mut pane, snapshot) = capture_fixture();
        pane.project = Some(project_fixture());
        let registry = capture_registry(&pane);
        let mut state = Controller::new(&registry);
        let target = SidebarTarget::Pane {
            workspace: "work".into(),
            pane: pane.id.clone(),
        };
        state.sidebar.cursor = Some(target.clone());
        let mut surface = capture_surface();
        let size = surface.frame.size;
        let host = bkpr_tui_framework::ColorProbe {
            truecolor: true,
            foreground: Some([220; 3]),
            background: Some([20; 3]),
            ..Default::default()
        };
        let mut theme = Theme::default();
        let mut raised = Theme::default();
        crate::appearance::update_theme(&mut theme, &host);
        crate::appearance::update_region_theme(
            &mut raised,
            &host,
            crate::appearance::Region::Panel,
        );
        let raised_bg = raised.background(Role::Panel, false);
        assert_ne!(raised_bg, theme.background(Role::Base, false));
        for (visible, keyboard) in [(true, false), (true, true), (false, false)] {
            state.sidebar.active = keyboard;
            state.sidebar.hover = (visible && !keyboard).then(|| target.clone());
            let context = || FixtureChrome {
                size,
                state: &state,
                registry: &registry,
                rects: &[],
                pane_graphics: &[],
                guide_rows: 0,
                sidebar_popup: visible.then_some((&target, raised_bg)),
            };
            let mut projects = Vec::new();
            paint_fixture(
                &mut surface,
                context(),
                |_| None,
                |_| Some(&snapshot),
                |_| None,
                &mut projects,
            );
            style_fixture(
                &mut surface,
                &theme,
                context(),
                |_| Some(&snapshot),
                &ProjectPalette::default(),
                &projects,
                &mut Vec::new(),
            );
            let sidebar = screen_geometry(size, state.sidebar.preferred_columns).0;
            for (index, entry) in state.sidebar.rows.iter().enumerate() {
                if entry.target.as_ref() != Some(&target) {
                    continue;
                }
                let cells = &surface.frame.rows[index + 2].cells;
                let expected = if visible {
                    raised_bg
                } else {
                    theme.background(Role::Base, true)
                };
                assert!(
                    cells[1..usize::from(sidebar.width)]
                        .iter()
                        .all(|cell| cell.style.background_source == expected)
                );
                if visible {
                    assert_eq!(cells[1].text, " ");
                } else if matches!(entry.kind, SidebarRowKind::Pane { .. }) {
                    assert!(matches!(cells[1].text.as_str(), "╰" | "├"));
                }
            }
            assert_eq!(
                surface.frame.rows[0].cells[1].style.background_source,
                theme.background(Role::Base, false)
            );
        }
    }
    #[test]
    fn popup_keeps_native_keyboard_selection_when_rgb_is_unavailable() {
        let (pane, snapshot) = capture_fixture();
        let registry = capture_registry(&pane);
        let mut state = Controller::new(&registry);
        state.sidebar.active = true;
        let target = SidebarTarget::Pane {
            workspace: "work".into(),
            pane: pane.id.clone(),
        };
        state.sidebar.cursor = Some(target.clone());
        let mut surface = capture_surface();
        let size = surface.frame.size;
        let mut theme = Theme::default();
        crate::appearance::update_theme(&mut theme, &Default::default());
        let context = || FixtureChrome {
            size,
            state: &state,
            registry: &registry,
            rects: &[],
            pane_graphics: &[],
            guide_rows: 0,
            sidebar_popup: Some((&target, ColorSource::Default)),
        };
        paint_fixture(
            &mut surface,
            context(),
            |_| None,
            |_| Some(&snapshot),
            |_| None,
            &mut Vec::new(),
        );
        style_fixture(
            &mut surface,
            &theme,
            context(),
            |_| Some(&snapshot),
            &ProjectPalette::default(),
            &[],
            &mut Vec::new(),
        );
        let row = state
            .sidebar
            .rows
            .iter()
            .position(|entry| matches!(entry.kind, SidebarRowKind::Pane { .. }))
            .unwrap()
            + 2;
        assert!(
            surface.frame.rows[row]
                .cells
                .iter()
                .any(|cell| cell.text != " " && cell.style.inverse)
        );
        assert_eq!(surface.frame.rows[row].cells[1].text, " ");
    }

    fn zoom_registry() -> (RegistrySnapshot, LayoutNode) {
        let (pane, _) = capture_fixture();
        let mut second = pane.clone();
        second.id = "second".into();
        let layout = LayoutNode::Split {
            axis: Axis::Horizontal,
            ratio: 500,
            first: Box::new(leaf(&pane.id)),
            second: Box::new(leaf("second")),
        };
        let registry = RegistrySnapshot {
            graphical_panes: Vec::new(),
            chat_panes: Vec::new(),
            revision: 1,
            workspaces: vec![Workspace {
                id: "work".into(),
                name: "Work".into(),
                revision: 1,
                windows: vec![Window {
                    id: "work-window".into(),
                    name: "Window".into(),
                    revision: 1,
                    layout: Some(layout.clone()),
                }],
            }],
            panes: vec![pane, second],
        };
        (registry, layout)
    }

    #[test]
    fn zoom_is_local_and_ends_on_focus_close_or_external_layout_change() {
        let (registry, layout) = zoom_registry();
        let mut state = Controller::new(&registry);
        assert_eq!(state.focused.as_deref(), Some("pane"));
        assert!(state.can_toggle_zoom(&registry));
        assert!(state.toggle_zoom(&registry));
        assert_eq!(state.zoom_pane(), Some("pane"));
        assert!(state.zoomed());
        assert_eq!(
            serde_json::to_value(&registry).unwrap()["workspaces"][0]["windows"][0]["layout"],
            serde_json::to_value(&layout).unwrap()
        );
        assert!(state.toggle_zoom(&registry));
        assert_eq!(state.zoom_pane(), None);

        assert!(state.toggle_zoom(&registry));
        state.focus("second".into());
        assert_eq!(state.zoom_pane(), None);
        state.focus("pane".into());
        assert!(state.toggle_zoom(&registry));
        state.cycle_pane(&registry);
        assert_eq!(state.zoom_pane(), None);
        state.focus("pane".into());
        assert!(state.toggle_zoom(&registry));
        state.switch_window("work-window".into(), &registry);
        assert_eq!(state.zoom_pane(), Some("pane"));

        let mut changed = registry.clone();
        changed.workspaces[0].windows[0].revision += 1;
        if let Some(LayoutNode::Split { ratio, .. }) = &mut changed.workspaces[0].windows[0].layout
        {
            *ratio = 700;
        }
        state.reconcile(&changed);
        assert_eq!(state.zoom_pane(), None);

        state.focus("pane".into());
        assert!(state.toggle_zoom(&changed));
        let mut closed = changed.clone();
        closed.panes.retain(|pane| pane.id != "pane");
        closed.workspaces[0].windows[0].revision += 1;
        closed.workspaces[0].windows[0].layout = Some(leaf("second"));
        state.reconcile(&closed);
        assert_eq!(state.zoom_pane(), None);
        assert_eq!(state.focused.as_deref(), Some("second"));
        assert!(!state.can_toggle_zoom(&closed));
        assert!(!state.toggle_zoom(&closed));
    }

    #[test]
    fn zoom_badge_is_visible_in_plain_and_fallback_chrome_and_replaced_by_raised_material() {
        let (registry, _) = zoom_registry();
        let mut state = Controller::new(&registry);
        assert!(state.toggle_zoom(&registry));
        let size = capture_surface().frame.size;
        let (_, area) = screen_geometry(size, state.sidebar.preferred_columns);
        let rects = vec![("pane".into(), area)];
        let label_row = |surface: &UiSurface| {
            surface.frame.rows[usize::from(area.y)].cells
                [usize::from(area.x + 1)..usize::from(area.x + 7)]
                .iter()
                .map(|cell| cell.text.as_str())
                .collect::<String>()
        };
        for (pane_graphics, material_ready) in
            [(&[][..], false), (std::slice::from_ref(&area), true)]
        {
            let mut surface = capture_surface();
            let context = || FixtureChrome {
                size,
                state: &state,
                registry: &registry,
                rects: &rects,
                pane_graphics,
                guide_rows: 0,
                sidebar_popup: None,
            };
            paint_fixture(
                &mut surface,
                context(),
                |_| None,
                |_| None,
                |_| None,
                &mut Vec::new(),
            );
            let mut theme = Theme::default();
            crate::appearance::update_theme(&mut theme, &Default::default());
            style_fixture(
                &mut surface,
                &theme,
                context(),
                |_| None,
                &ProjectPalette::default(),
                &[],
                &mut Vec::new(),
            );
            let row = &surface.frame.rows[usize::from(area.y)];
            if material_ready {
                assert!(
                    label_row(&surface).trim().is_empty(),
                    "raised fancy material replaces the border and ZOOM label"
                );
                assert_ne!(
                    row.cells[usize::from(area.x + 2)].style.foreground_source,
                    theme.ink(Role::Warning, false)
                );
                assert!(
                    row.cells[usize::from(area.x)].text.trim().is_empty(),
                    "fancy material replaces the border glyphs"
                );
            } else {
                assert_eq!(label_row(&surface), " ZOOM ");
                assert_eq!(
                    row.cells[usize::from(area.x + 2)].style.foreground_source,
                    theme.ink(Role::Warning, false)
                );
            }
        }
        assert!(state.toggle_zoom(&registry));
        let mut unzoomed = capture_surface();
        paint_fixture(
            &mut unzoomed,
            FixtureChrome {
                size,
                state: &state,
                registry: &registry,
                rects: &rects,
                pane_graphics: &[],
                guide_rows: 0,
                sidebar_popup: None,
            },
            |_| None,
            |_| None,
            |_| None,
            &mut Vec::new(),
        );
        assert_eq!(label_row(&unzoomed), "──────");
    }

    type HoverFixture = (
        Controller,
        RegistrySnapshot,
        Vec<(String, Rect)>,
        std::collections::HashMap<String, PaneSnapshot>,
    );

    fn hover_fixture() -> HoverFixture {
        let (mut pane_a, snapshot_a) = capture_fixture();
        pane_a.id = "pane-a".into();
        pane_a.title = "pane-a".into();
        pane_a.workspace_id = Some("work".into());
        pane_a.window_id = Some("work-window".into());
        let mut pane_b = pane_a.clone();
        pane_b.id = "pane-b".into();
        pane_b.title = "pane-b".into();
        let mut snapshot_b = snapshot_a.clone();
        snapshot_b.pane_id = "pane-b".into();
        let mut registry = capture_registry(&pane_a);
        registry.revision = 2;
        registry.panes.push(pane_b.clone());
        registry.workspaces[0].windows[0].layout = Some(LayoutNode::Split {
            axis: Axis::Horizontal,
            ratio: 500,
            first: Box::new(leaf("pane-a")),
            second: Box::new(leaf("pane-b")),
        });
        let mut state = Controller::new(&registry);
        state.focused = Some("pane-a".into());
        state.workspace = Some("work".into());
        state.window = Some("work-window".into());
        let size = capture_surface().frame.size;
        let (_, body) = screen_geometry(size, None);
        let rects = vec![
            (
                "pane-a".into(),
                Rect {
                    x: body.x,
                    y: body.y,
                    width: 30,
                    height: 8,
                },
            ),
            (
                "pane-b".into(),
                Rect {
                    x: body.x + 29,
                    y: body.y,
                    width: 30,
                    height: 8,
                },
            ),
        ];
        let snapshots = std::collections::HashMap::from([
            ("pane-a".into(), snapshot_a),
            ("pane-b".into(), snapshot_b),
        ]);
        (state, registry, rects, snapshots)
    }

    #[test]
    fn hovered_visible_pane_requires_active_owner_pane_target_and_visible_rect() {
        let active = FIXTURE_OWNER;
        let rects = vec![(
            "pane-b".to_owned(),
            Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
        )];
        let pane_target = crate::tree::Target {
            owner: active,
            node: crate::tree::Node::Native(SidebarTarget::Pane {
                workspace: "work".into(),
                pane: "pane-b".into(),
            }),
        };
        assert_eq!(
            hovered_visible_pane(Some(&pane_target), active, &rects),
            Some("pane-b")
        );
        let hidden = crate::tree::Target {
            owner: active,
            node: crate::tree::Node::Native(SidebarTarget::Pane {
                workspace: "work".into(),
                pane: "pane-c".into(),
            }),
        };
        assert_eq!(hovered_visible_pane(Some(&hidden), active, &rects), None);
        let other_workspace = crate::tree::Target {
            owner: active,
            node: crate::tree::Node::Native(SidebarTarget::Pane {
                workspace: "other".into(),
                pane: "pane-c".into(),
            }),
        };
        assert_eq!(
            hovered_visible_pane(Some(&other_workspace), active, &rects),
            None
        );
        let workspace = crate::tree::Target {
            owner: active,
            node: crate::tree::Node::Native(SidebarTarget::Workspace("work".into())),
        };
        assert_eq!(hovered_visible_pane(Some(&workspace), active, &rects), None);
        let window = crate::tree::Target {
            owner: active,
            node: crate::tree::Node::Native(SidebarTarget::Window {
                workspace: "work".into(),
                window: "work-window".into(),
            }),
        };
        assert_eq!(hovered_visible_pane(Some(&window), active, &rects), None);
        let foreign = crate::tree::Target {
            owner: crate::tree::Owner {
                slot: 1,
                generation: active.generation,
            },
            node: pane_target.node.clone(),
        };
        assert_eq!(hovered_visible_pane(Some(&foreign), active, &rects), None);
        assert_eq!(hovered_visible_pane(None, active, &rects), None);
    }

    #[test]
    fn pane_frame_state_prefers_focus_over_hover() {
        use bkpr_tui_framework::window::PaneChrome;
        let (mut state, registry, rects, _) = hover_fixture();
        let size = capture_surface().frame.size;
        let states = |state: &Controller, hovered: Option<&str>| {
            let fixture = FixtureChrome {
                size,
                state,
                registry: &registry,
                rects: &rects,
                pane_graphics: &[],
                guide_rows: 0,
                sidebar_popup: None,
            };
            let context = fixture.native_with_hovered(hovered);
            context
                .pane_frames()
                .map(|(_, chrome)| chrome)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            states(&state, Some("pane-b")),
            vec![PaneChrome::Focused, PaneChrome::Hovered]
        );
        assert_eq!(
            states(&state, Some("pane-a")),
            vec![PaneChrome::Focused, PaneChrome::Normal]
        );
        state.focused = Some("pane-b".into());
        assert_eq!(
            states(&state, Some("pane-b")),
            vec![PaneChrome::Normal, PaneChrome::Focused]
        );
    }

    #[test]
    fn plain_pane_hover_marks_corners_links_sidebar_row_and_coexists_with_popup() {
        let (mut state, registry, rects, snapshots) = hover_fixture();
        let size = capture_surface().frame.size;
        let target_b = SidebarTarget::Pane {
            workspace: "work".into(),
            pane: "pane-b".into(),
        };
        state.sidebar.hover = Some(target_b.clone());
        let fixture = FixtureChrome {
            size,
            state: &state,
            registry: &registry,
            rects: &rects,
            pane_graphics: &[],
            guide_rows: 0,
            sidebar_popup: None,
        };
        let tree = fixture_tree(&fixture, |_| None, |id| snapshots.get(id), |_| None);
        let mut host = bkpr_tui_framework::ColorProbe {
            truecolor: true,
            foreground: Some([220; 3]),
            background: Some([20; 3]),
            ..Default::default()
        };
        host.palette.insert(4, [70, 120, 220]);
        host.palette.insert(6, [65, 190, 195]);
        let mut theme = Theme::default();
        crate::appearance::update_theme(&mut theme, &host);
        let hover_ink = theme.ink(Role::HoverBorder, false);
        let focus_ink = theme.ink(Role::FocusedBorder, false);
        let border_ink = theme.ink(Role::Border, false);
        let (&a, &b) = (&rects[0].1, &rects[1].1);
        let cell = |surface: &UiSurface, x: u16, y: u16| {
            let cell = &surface.frame.rows[usize::from(y)].cells[usize::from(x)];
            (cell.text.to_string(), cell.style.foreground_source)
        };
        let mut surface = capture_surface();
        let mut projects = Vec::new();
        let mut titles = Vec::new();
        let idle_hits = tree_chrome(
            &mut surface,
            TreeChromeContext {
                native: fixture.native_with_hovered(None),
                tree: &tree,
                active: FIXTURE_OWNER,
                popup: None,
            },
            &mut projects,
            &mut titles,
        );
        let idle_cursor = surface.frame.cursor.clone();
        let hovered_hits = tree_chrome(
            &mut surface,
            TreeChromeContext {
                native: fixture.native_with_hovered(Some("pane-b")),
                tree: &tree,
                active: FIXTURE_OWNER,
                popup: None,
            },
            &mut projects,
            &mut titles,
        );
        assert_eq!(hovered_hits, idle_hits, "hover must not change hit rows");
        assert_eq!(
            surface.frame.cursor, idle_cursor,
            "hover must not move the logical cursor"
        );
        let mut foregrounds = Vec::new();
        let mut guides = GuideProjection::default();
        theme_tree_chrome(
            &mut surface,
            &theme,
            TreeChromeContext {
                native: fixture.native_with_hovered(Some("pane-b")),
                tree: &tree,
                active: FIXTURE_OWNER,
                popup: None,
            },
            &ProjectPalette::default(),
            &projects,
            (&mut foregrounds, &mut guides),
        );
        assert_eq!(
            cell(&surface, b.x + b.width - 1, b.y),
            ("┓".into(), hover_ink)
        );
        assert_eq!(cell(&surface, b.x + 5, b.y), ("─".into(), border_ink));
        assert_eq!(cell(&surface, a.x, a.y), ("╭".into(), focus_ink));
        let row = hovered_hits
            .iter()
            .find(|(target, _)| {
                matches!(
                    &target.node,
                    crate::tree::Node::Native(SidebarTarget::Pane { pane, .. }) if pane == "pane-b"
                )
            })
            .expect("pane-b sidebar row")
            .1;
        assert_eq!(
            surface.frame.rows[usize::from(row)].cells[0]
                .style
                .background_source,
            hover_ink
        );
        let popup_target = crate::tree::Target {
            owner: FIXTURE_OWNER,
            node: crate::tree::Node::Native(target_b.clone()),
        };
        let mut surface = capture_surface();
        tree_chrome(
            &mut surface,
            TreeChromeContext {
                native: fixture.native_with_hovered(Some("pane-b")),
                tree: &tree,
                active: FIXTURE_OWNER,
                popup: Some((&popup_target, ColorSource::Rgb([3, 4, 5]))),
            },
            &mut projects,
            &mut titles,
        );
        theme_tree_chrome(
            &mut surface,
            &theme,
            TreeChromeContext {
                native: fixture.native_with_hovered(Some("pane-b")),
                tree: &tree,
                active: FIXTURE_OWNER,
                popup: Some((&popup_target, ColorSource::Rgb([3, 4, 5]))),
            },
            &ProjectPalette::default(),
            &projects,
            (&mut foregrounds, &mut guides),
        );
        assert_eq!(cell(&surface, b.x + b.width - 1, b.y).1, hover_ink);
        assert_eq!(
            surface.frame.rows[usize::from(row)].cells[0]
                .style
                .background_source,
            hover_ink
        );
        let pane_graphics = [b];
        let rich_fixture = FixtureChrome {
            size,
            state: &state,
            registry: &registry,
            rects: &rects,
            pane_graphics: &pane_graphics,
            guide_rows: 0,
            sidebar_popup: None,
        };
        let mut rich_surface = capture_surface();
        tree_chrome(
            &mut rich_surface,
            TreeChromeContext {
                native: rich_fixture.native_with_hovered(Some("pane-b")),
                tree: &tree,
                active: FIXTURE_OWNER,
                popup: Some((&popup_target, ColorSource::Rgb([3, 4, 5]))),
            },
            &mut projects,
            &mut titles,
        );
        theme_tree_chrome(
            &mut rich_surface,
            &theme,
            TreeChromeContext {
                native: rich_fixture.native_with_hovered(Some("pane-b")),
                tree: &tree,
                active: FIXTURE_OWNER,
                popup: Some((&popup_target, ColorSource::Rgb([3, 4, 5]))),
            },
            &ProjectPalette::default(),
            &projects,
            (&mut foregrounds, &mut guides),
        );
        assert_eq!(
            rich_surface.frame.rows[usize::from(row)].cells[0]
                .style
                .background_source,
            hover_ink
        );
        let mut surface = capture_surface();
        tree_chrome(
            &mut surface,
            TreeChromeContext {
                native: fixture.native_with_hovered(None),
                tree: &tree,
                active: FIXTURE_OWNER,
                popup: None,
            },
            &mut projects,
            &mut titles,
        );
        theme_tree_chrome(
            &mut surface,
            &theme,
            TreeChromeContext {
                native: fixture.native_with_hovered(None),
                tree: &tree,
                active: FIXTURE_OWNER,
                popup: None,
            },
            &ProjectPalette::default(),
            &projects,
            (&mut foregrounds, &mut guides),
        );
        assert_eq!(
            cell(&surface, b.x + b.width - 1, b.y),
            ("╮".into(), border_ink)
        );
        assert_ne!(
            surface.frame.rows[usize::from(row)].cells[0]
                .style
                .background_source,
            hover_ink
        );
    }
}
