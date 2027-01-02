//! Passive sidebar metadata projected into the existing single scene compositor.
//! Inspired by Bkpr main's MIT-licensed ui.rs tooltip model; this implementation
//! uses only pane-first protocol facts, without the old Zellij overlay transport.
use crate::controller::SidebarTarget;
use crate::metadata::{self, Paragraph, ProjectSpan};
use crate::project_colors::{ProjectPalette, ProjectSlots};
use crate::tree::{ChatCatalog, ChatLines, attention_posts, attention_questions};
use bkpr_protocol::{CiRefreshTarget, PaneSnapshot, RegistrySnapshot, Size};
use bkpr_tui_framework::button::State as ButtonState;
use bkpr_tui_framework::overlay::Placement;
use bkpr_tui_framework::{
    ForegroundSpan, Rect, Role, RoleSpan, Theme, UiSurface,
    window::{self, PopupRim},
};
use std::ops::Range;
use std::sync::Arc;

pub const SURFACE_ID: &str = "ui:tooltip";

pub struct Content {
    rows: Vec<Paragraph>,
}

fn content_rect(size: Size) -> Rect {
    let mut rect = window::content(size);
    // Match finder/guide padding: corner cells are not wholly opaque in the
    // rounded physical contour and cannot hold the first or last text glyph.
    if rect.width > 2 {
        rect.x += 1;
        rect.width -= 2;
    }
    rect
}

fn belongs(registry: &RegistrySnapshot, target: &SidebarTarget) -> bool {
    let Some(workspace) = registry
        .workspaces
        .iter()
        .find(|w| w.id == target.workspace())
    else {
        return false;
    };
    match target {
        SidebarTarget::Workspace(_) => true,
        SidebarTarget::Window { window, .. } => workspace.windows.iter().any(|w| &w.id == window),
        SidebarTarget::Pane { pane, .. } => registry.panes.iter().any(|p| {
            p.id == *pane
                && p.workspace_id.as_deref() == Some(workspace.id.as_str())
                && workspace
                    .windows
                    .iter()
                    .any(|window| Some(&window.id) == p.window_id.as_ref())
        }),
    }
}

fn project_identity(project: &bkpr_protocol::ProjectSnapshot) -> &std::path::Path {
    project
        .repository
        .as_ref()
        .map_or(project.cwd.as_path(), |repository| {
            repository.common_dir.as_path()
        })
}

fn same_project_context(
    left: &bkpr_protocol::ProjectSnapshot,
    right: &bkpr_protocol::ProjectSnapshot,
) -> bool {
    left.state == right.state
        && left.error == right.error
        && left.ci == right.ci
        && match (&left.repository, &right.repository) {
            (Some(left), Some(right)) => left == right,
            (None, None) => left.cwd == right.cwd,
            _ => false,
        }
}
/// Snapshot is optional and must already be held by the frontend. No attachment,
/// filesystem discovery, forge requests, or hidden-pane reads are performed.
pub fn build_content<'a>(
    registry: &RegistrySnapshot,
    target: &SidebarTarget,
    projects: &ProjectSlots,
    snapshot: impl Fn(&str) -> Option<&'a PaneSnapshot>,
) -> Option<Content> {
    if !belongs(registry, target) {
        return None;
    }
    let workspace = registry
        .workspaces
        .iter()
        .find(|workspace| workspace.id == target.workspace())?;
    if let SidebarTarget::Pane { pane, .. } = target {
        let pane = registry
            .panes
            .iter()
            .find(|candidate| candidate.id == *pane)?;
        return Some(Content {
            rows: metadata::content(
                pane,
                registry,
                snapshot(&pane.id),
                true,
                pane.project
                    .as_ref()
                    .and_then(|project| projects.slot(project)),
            ),
        });
    }
    let window = target
        .window()
        .and_then(|id| workspace.windows.iter().find(|window| window.id == id));
    let panes: Vec<_> = registry
        .panes
        .iter()
        .filter(|pane| {
            pane.workspace_id.as_deref() == Some(workspace.id.as_str())
                && window.is_none_or(|window| pane.window_id.as_ref() == Some(&window.id))
        })
        .collect();
    let mut rows = vec![
        Paragraph::new(
            window.map_or(workspace.name.as_str(), |window| window.name.as_str()),
            Role::Title,
        ),
        Paragraph::new(
            if window.is_some() {
                format!("{} · {} terminals", workspace.name, panes.len())
            } else {
                format!(
                    "{} windows · {} terminals",
                    workspace.windows.len(),
                    panes.len()
                )
            },
            Role::Muted,
        ),
        Paragraph::new("", Role::Panel),
        Paragraph::new("Terminals", Role::Title),
    ];
    for pane in &panes {
        rows.push(metadata::pane_summary(pane, snapshot(&pane.id), true));
    }
    if panes.is_empty() {
        rows.push(Paragraph::new(
            if window.is_some() {
                "No terminals in this window"
            } else {
                "No terminals in this workspace"
            },
            Role::Muted,
        ));
    }

    // Canonical Git common-dir groups linked worktrees into one project. Keep
    // distinct supplied contexts (branch, changes, freshness) within that group;
    // a stale pane must never make a ready sibling's facts appear current.
    let mut project_groups: Vec<Vec<&bkpr_protocol::ProjectSnapshot>> = Vec::new();
    for project in panes.iter().filter_map(|pane| pane.project.as_ref()) {
        let identity = project_identity(project);
        if let Some(group) = project_groups
            .iter_mut()
            .find(|group| project_identity(group[0]) == identity)
        {
            if !group
                .iter()
                .any(|prior| same_project_context(prior, project))
            {
                group.push(project);
            }
        } else {
            project_groups.push(vec![project]);
        }
    }
    if project_groups.is_empty() {
        rows.push(Paragraph::new("", Role::Panel));
        rows.push(Paragraph::new("Context", Role::Title));
        rows.push(Paragraph::new("No project metadata available", Role::Muted));
    }
    for group in project_groups {
        rows.push(Paragraph::new("", Role::Panel));
        rows.push(crate::ci::repository_heading(
            group[0],
            projects.slot(group[0]),
        ));
        let mut requests = std::collections::BTreeSet::new();
        for project in &group {
            if let Some(ci) = &project.ci
                && let Some(request) = &ci.change_request
                && requests.insert((&ci.repository, request.number))
            {
                if requests.len() > 1 {
                    rows.push(crate::ci::repository_heading(
                        project,
                        projects.slot(project),
                    ));
                }
                crate::ci::request_content(ci, &mut rows);
            }
        }
        let mut sources: Vec<&bkpr_protocol::ProjectSnapshot> = Vec::new();
        for (index, project) in group.iter().enumerate() {
            if index > 0 {
                rows.push(Paragraph::new("", Role::Panel));
            }
            metadata::project_content(Some(project), false, projects.slot(project), &mut rows);
            let Some(ci) = &project.ci else {
                continue;
            };
            if let Some(prior) = sources.iter_mut().find(|prior| {
                let old = prior.ci.as_ref().unwrap();
                old.repository == ci.repository
                    && old.head_sha == ci.head_sha
                    && old.local_head_sha == ci.local_head_sha
                    && old.checked_ref == ci.checked_ref
                    && old.change_request.as_ref().map(|request| request.number)
                        == ci.change_request.as_ref().map(|request| request.number)
            }) {
                let old = prior.ci.as_ref().unwrap();
                if ci.updated_at > old.updated_at
                    || (ci.updated_at == old.updated_at
                        && crate::ci::state(ci) == bkpr_protocol::CiStatus::Unknown)
                {
                    *prior = project;
                }
            } else {
                sources.push(project);
            }
        }
        if sources.is_empty() {
            crate::ci::content(Some(group[0]), None, false, &mut rows);
        }
        for project in sources {
            let pane = panes.iter().find(|pane| {
                pane.project
                    .as_ref()
                    .is_some_and(|candidate| std::ptr::eq(candidate, project))
            });
            crate::ci::content(
                Some(project),
                pane.map(|pane| pane.id.as_str()),
                false,
                &mut rows,
            );
        }
    }
    Some(Content { rows })
}

/// Whether `target` is the chat pane of a workspace in `registry`.
fn is_chat(registry: &RegistrySnapshot, target: &SidebarTarget) -> bool {
    matches!(target, SidebarTarget::Pane { workspace, pane }
        if registry
            .chat_panes
            .iter()
            .any(|chat| chat.id == *pane && chat.workspace_id == *workspace))
}

/// Project the cached attention of one workspace's channels.
fn chat_content(chat: Option<&ChatLines>, workspace: &str) -> Content {
    let mut rows = vec![Paragraph::new(
        format!("{} Chat", crate::controller::CHAT),
        Role::Title,
    )];
    match chat.map(|chat| (&chat.catalog, chat.workspaces.get(workspace))) {
        None | Some((ChatCatalog::Loading, _)) => {
            rows.push(Paragraph::new("Loading channels…", Role::Muted));
        }
        Some((ChatCatalog::Unavailable(error), _)) => {
            rows.push(Paragraph::new("Channels unavailable", Role::Error));
            rows.push(Paragraph::new(error, Role::Muted));
        }
        Some((ChatCatalog::Ready, None)) => {
            rows.push(Paragraph::new("No channels", Role::Muted));
        }
        Some((ChatCatalog::Ready, Some(line))) if line.channels.is_empty() => {
            rows.push(Paragraph::new("Nothing needs attention", Role::Muted));
        }
        Some((ChatCatalog::Ready, Some(line))) => {
            let channels = line.channels.len();
            let posts = attention_posts(&line.channels);
            if posts.is_some() && channels > 1 {
                rows[0].right_or_omit(format!("{channels} channels"), Role::Muted);
            }
            let questions = attention_questions(&line.channels);
            if questions != 0 {
                let noun = if questions == 1 {
                    "question"
                } else {
                    "questions"
                };
                rows.push(
                    Paragraph::new(format!("{questions} open {noun}"), Role::Warning)
                        .whole_numbers(),
                );
            }
            let summary = match (posts, channels) {
                (Some(0), _) => None,
                (Some(1), _) => Some("1 post needs attention".to_owned()),
                (Some(posts), _) => Some(format!("{posts} posts need attention")),
                (None, _) if questions != 0 => Some("Unread attention is uncounted".to_owned()),
                (None, 1) => Some("1 channel needs attention".to_owned()),
                (None, _) => Some(format!("{channels} channels need attention")),
            };
            if let Some(summary) = summary {
                rows.push(Paragraph::new(summary, Role::Warning).whole_numbers());
            }
            rows.push(Paragraph::new("", Role::Panel));
            rows.extend(line.channels.iter().map(|channel| {
                let mut row = Paragraph::new(&channel.name, Role::Panel);
                match (channel.questions, channel.posts) {
                    (0, Some(posts)) => row.right_whole(posts.to_string(), Role::Warning),
                    (0, None) => row.right_whole("uncounted", Role::Muted),
                    (questions, Some(0)) => row.right_whole(format!("{questions}q"), Role::Warning),
                    (questions, Some(posts)) => {
                        row.right_whole(format!("{questions}q · {posts}"), Role::Warning)
                    }
                    (questions, None) => {
                        row.right_whole(format!("{questions}q · uncounted"), Role::Warning)
                    }
                }
                row
            }));
        }
    }
    Content { rows }
}

struct Source<'a> {
    owner: crate::tree::Owner,
    registry: &'a RegistrySnapshot,
    projects: &'a ProjectSlots,
}

struct ContentKey {
    owner: crate::tree::Owner,
    target: Option<SidebarTarget>,
    group: Option<crate::controller::SessionGroup>,
    /// The catalog revision behind a chat pane's rows, compared by allocation.
    chat: Option<Arc<ChatLines>>,
    registry_revision: u64,
    snapshots: Vec<(String, Option<SnapshotKey>)>,
}
#[derive(Clone, PartialEq, Eq)]
struct SnapshotKey {
    pane_id: String,
    program_identity: Option<bkpr_protocol::ProcessIdentity>,
    pid: Option<u32>,
    lifecycle: String,
    error: Option<String>,
}
impl SnapshotKey {
    fn new(snapshot: &PaneSnapshot) -> Self {
        Self {
            pane_id: snapshot.pane_id.clone(),
            program_identity: snapshot.program_identity.clone(),
            pid: snapshot.pid,
            lifecycle: snapshot.lifecycle.clone(),
            error: snapshot.error.clone(),
        }
    }
    fn matches(&self, snapshot: &PaneSnapshot) -> bool {
        self.pane_id == snapshot.pane_id
            && self.program_identity == snapshot.program_identity
            && self.pid == snapshot.pid
            && self.lifecycle == snapshot.lifecycle
            && self.error == snapshot.error
    }
}
#[derive(Clone, PartialEq, Eq)]
struct PaintKey {
    screen: Size,
    sidebar_width: u16,
    anchor: Range<u16>,
    scroll: usize,
}

/// An exact owner, target and screen rectangle captured on primary press.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ButtonGesture {
    owner: crate::tree::Owner,
    rect: Rect,
    action: metadata::ButtonAction,
}

/// A metadata action admitted by release on the original painted target.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ButtonAction {
    /// Copy the exact bound identity owned by this attachment.
    Copy {
        owner: crate::tree::Owner,
        target: metadata::IdentityCopy,
    },
    /// Refresh the precise retained CI source owned by this attachment.
    Refresh {
        owner: crate::tree::Owner,
        target: CiRefreshTarget,
    },
}

fn screen_rect(rect: Rect, outer: Rect) -> Rect {
    Rect {
        x: outer.x + rect.x,
        y: outer.y + rect.y,
        ..rect
    }
}

/// Retained passive surface. Ownership of hover/keyboard selection and focus
/// remains with App; paint never selects a pane or installs a cursor.
pub struct Popover {
    pub surface: UiSurface,
    content_key: Option<ContentKey>,
    content: Option<Content>,
    paint_key: Option<PaintKey>,
    rect: Option<Rect>,
    scroll: usize,
    max_scroll: usize,
    roles: Vec<RoleSpan>,
    projects: Vec<ProjectSpan>,
    foregrounds: Vec<ForegroundSpan>,
    buttons: Vec<(Rect, metadata::ButtonAction)>,
    links: Vec<(u16, u16, u16, String)>,
    refresh_pending: Option<(crate::tree::Owner, CiRefreshTarget)>,
    rim: Option<PopupRim>,
}
impl Popover {
    pub fn new(screen: Size) -> Self {
        Self {
            surface: UiSurface::new(Size {
                cols: 1,
                rows: 1,
                ..screen
            }),
            content_key: None,
            content: None,
            paint_key: None,
            rect: None,
            scroll: 0,
            max_scroll: 0,
            roles: Vec::new(),
            projects: Vec::new(),
            foregrounds: Vec::new(),
            rim: Some(PopupRim::Outline),
            buttons: Vec::new(),
            links: Vec::new(),
            refresh_pending: None,
        }
    }
    /// Select the plain rim, or omit it when the joined material owns the edges.
    pub(crate) fn set_rim(&mut self, rim: Option<PopupRim>) -> bool {
        if self.rim == rim {
            return false;
        }
        self.rim = rim;
        self.paint_key = None;
        true
    }

    pub fn hide(&mut self) {
        self.content_key = None;
        self.content = None;
        self.paint_key = None;
        self.rect = None;
        self.scroll = 0;
        self.max_scroll = 0;
        self.buttons.clear();
        self.clear_links();
    }
    fn clear_links(&mut self) {
        for (x, y, cells, _) in &self.links {
            if let Some(row) = self.surface.frame.rows.get_mut(usize::from(*y)) {
                for cell in row
                    .cells
                    .iter_mut()
                    .skip(usize::from(*x))
                    .take(usize::from(*cells))
                {
                    cell.hyperlink = None;
                }
            }
        }
        self.links.clear();
    }
    /// Positive values scroll down. Parent routes wheel input only over this rect.
    pub fn scroll_by(&mut self, rows: i32) {
        self.scroll = if rows < 0 {
            self.scroll.saturating_sub(rows.unsigned_abs() as usize)
        } else {
            self.scroll
                .saturating_add(rows as usize)
                .min(self.max_scroll)
        };
    }
    /// Resolve passive metadata exclusively through the target's immutable owner.
    pub(crate) fn paint_tree(
        &mut self,
        tree: &crate::tree::Tree,
        target: Option<&crate::tree::Target>,
        anchor: Range<u16>,
        sidebar_width: u16,
        screen: Size,
    ) -> Option<Rect> {
        let Some(target) = target else {
            self.hide();
            return None;
        };
        let Some(session) = tree.session(target.owner) else {
            self.hide();
            return None;
        };
        match &target.node {
            crate::tree::Node::Native(native) if is_chat(&session.registry, native) => {
                let chat = tree.chat_lines(target.owner);
                let current = self
                    .content_key
                    .as_ref()
                    .filter(|key| key.owner == target.owner && key.target.as_ref() == Some(native));
                let same_target = current.is_some();
                let unchanged = current
                    .is_some_and(|key| key.chat.as_ref().map(Arc::as_ptr) == chat.map(Arc::as_ptr));
                if !unchanged {
                    if !same_target {
                        self.scroll = 0;
                    }
                    self.content = Some(chat_content(chat.map(Arc::as_ref), native.workspace()));
                    self.content_key = Some(ContentKey {
                        owner: target.owner,
                        target: Some(native.clone()),
                        group: None,
                        chat: chat.cloned(),
                        registry_revision: session.registry.revision,
                        snapshots: Vec::new(),
                    });
                    self.paint_key = None;
                }
                self.layout(anchor, sidebar_width, screen)
            }
            crate::tree::Node::Native(native) => self.paint_owned(
                Source {
                    owner: target.owner,
                    registry: &session.registry,
                    projects: tree.project_slots(target.owner),
                },
                Some(native),
                anchor,
                sidebar_width,
                screen,
                |id| session.snapshots.get(id),
            ),
            crate::tree::Node::Session => {
                let unchanged = self.content_key.as_ref().is_some_and(|key| {
                    key.owner == target.owner
                        && key.target.is_none()
                        && key.group.as_ref() == Some(&session.group)
                });
                if !unchanged {
                    if !self
                        .content_key
                        .as_ref()
                        .is_some_and(|key| key.owner == target.owner && key.target.is_none())
                    {
                        self.scroll = 0;
                    }
                    self.content = Some(Content {
                        rows: vec![
                            Paragraph::new(&session.group.name, Role::Title),
                            Paragraph::new(
                                session.group.status.badge(),
                                session.group.status.role(),
                            ),
                            Paragraph::new(
                                session.group.host.as_deref().unwrap_or("Local session"),
                                Role::Muted,
                            ),
                            Paragraph::new(&session.group.detail, Role::Base),
                        ],
                    });
                    self.content_key = Some(ContentKey {
                        owner: target.owner,
                        target: None,
                        group: Some(session.group.clone()),
                        chat: None,
                        registry_revision: session.registry.revision,
                        snapshots: Vec::new(),
                    });
                    self.paint_key = None;
                }
                self.layout(anchor, sidebar_width, screen)
            }
        }
    }

    fn paint_owned<'a>(
        &mut self,
        source: Source<'_>,
        target: Option<&SidebarTarget>,
        anchor: Range<u16>,
        sidebar_width: u16,
        screen: Size,
        snapshot: impl Fn(&str) -> Option<&'a PaneSnapshot>,
    ) -> Option<Rect> {
        let Source {
            owner,
            registry,
            projects,
        } = source;
        let Some(target) = target.filter(|target| belongs(registry, target)) else {
            self.hide();
            return None;
        };
        if let Some((pending_owner, pending)) = &self.refresh_pending
            && (*pending_owner != owner
                || registry
                    .panes
                    .iter()
                    .find(|pane| pane.id == pending.pane_id)
                    .and_then(|pane| pane.project.as_ref())
                    .is_none_or(|project| !crate::ci::matches_target(project, pending)))
        {
            self.refresh_pending = None;
        }
        let unchanged = self.content_key.as_ref().is_some_and(|key| {
            key.owner == owner
                && key.target.as_ref() == Some(target)
                && key.registry_revision == registry.revision
                && key
                    .snapshots
                    .iter()
                    .all(|(pane, key)| match (key, snapshot(pane)) {
                        (None, None) => true,
                        (Some(key), Some(snapshot)) => key.matches(snapshot),
                        _ => false,
                    })
        });
        if !unchanged {
            if !self
                .content_key
                .as_ref()
                .is_some_and(|key| key.owner == owner && key.target.as_ref() == Some(target))
            {
                self.scroll = 0;
            }
            self.content = build_content(registry, target, projects, &snapshot);
            let workspace = registry
                .workspaces
                .iter()
                .find(|workspace| workspace.id == target.workspace())?;
            let snapshots = registry
                .panes
                .iter()
                .filter(|pane| match target {
                    SidebarTarget::Pane { pane: id, .. } => pane.id == *id,
                    SidebarTarget::Workspace(_) => {
                        pane.workspace_id.as_deref() == Some(workspace.id.as_str())
                    }
                    SidebarTarget::Window { window, .. } => {
                        pane.workspace_id.as_deref() == Some(workspace.id.as_str())
                            && pane.window_id.as_ref() == Some(window)
                    }
                })
                .map(|pane| (pane.id.clone(), snapshot(&pane.id).map(SnapshotKey::new)))
                .collect();
            self.content_key = Some(ContentKey {
                owner,
                target: Some(target.clone()),
                group: None,
                chat: None,
                registry_revision: registry.revision,
                snapshots,
            });
            self.paint_key = None;
        }
        self.layout(anchor, sidebar_width, screen)
    }

    fn layout(&mut self, anchor: Range<u16>, sidebar_width: u16, screen: Size) -> Option<Rect> {
        let key = PaintKey {
            screen,
            sidebar_width,
            anchor: anchor.clone(),
            scroll: self.scroll,
        };
        if self.paint_key.as_ref() == Some(&key) {
            return self.rect;
        }
        self.rect = None;
        self.paint_key = None;
        let content = self.content.as_ref()?;
        let raw = &content.rows;
        let preferred_width = raw
            .iter()
            .map(Paragraph::preferred_width)
            .max()
            .unwrap_or(1)
            .saturating_add(4)
            .clamp(24, 64) as u16;
        // Align the first content row, not the card's framing row, with the item.
        // Tiny-screen above/below placement still excludes every source row.
        let anchor = if screen.cols.saturating_sub(sidebar_width) >= 4 {
            anchor.start.saturating_sub(1)..anchor.end
        } else {
            anchor
        };
        let probe =
            Placement::beside(screen, sidebar_width, anchor.clone(), preferred_width, 24)?.outer;
        let local = Size {
            cols: probe.width,
            rows: probe.height,
            ..screen
        };
        let inner = content_rect(local);
        let mut wrapped = Vec::new();
        metadata::wrap(raw, inner.width, &mut wrapped);
        let wrapped_width = inner.width;
        let desired_height = wrapped
            .len()
            .saturating_add(if local.cols >= 3 && local.rows >= 3 {
                2
            } else {
                0
            })
            .clamp(1, 24) as u16;
        let rect = Placement::beside(
            screen,
            sidebar_width,
            anchor,
            preferred_width,
            desired_height,
        )?
        .outer;
        let local = Size {
            cols: rect.width,
            rows: rect.height,
            ..screen
        };
        let inner = content_rect(local);
        if inner.width != wrapped_width {
            wrapped.clear();
            metadata::wrap(raw, inner.width, &mut wrapped);
        }
        let overflowing = wrapped.len() > usize::from(inner.height);
        // Keep a useful content row even in a one-row terminal band.
        let footer = overflowing && inner.height > 1;
        let body_height = usize::from(inner.height).saturating_sub(usize::from(footer));
        self.max_scroll = wrapped.len().saturating_sub(body_height);
        self.scroll = self.scroll.min(self.max_scroll);
        let mut lines = self.rim.map_or_else(Vec::new, |rim| rim.rows(local, ""));
        self.roles = window::theme_spans(local).to_vec();
        self.projects.clear();
        self.buttons.clear();
        self.clear_links();
        for (index, line) in wrapped
            .iter()
            .skip(self.scroll)
            .take(body_height)
            .enumerate()
        {
            self.roles.push(RoleSpan {
                rect: Rect {
                    x: inner.x,
                    y: inner.y + index as u16,
                    width: inner.width,
                    height: 1,
                },
                role: line.role,
            });
            self.roles.extend(line.spans.iter().map(|span| RoleSpan {
                rect: Rect {
                    x: inner.x + span.rect.x,
                    y: inner.y + index as u16,
                    ..span.rect
                },
                role: span.role,
            }));
            self.projects
                .extend(line.projects.iter().map(|span| ProjectSpan {
                    rect: Rect {
                        x: inner.x + span.rect.x,
                        y: inner.y + index as u16,
                        ..span.rect
                    },
                    slot: span.slot,
                }));
            if let Some((cells, url)) = &line.link {
                self.links
                    .push((inner.x, inner.y + index as u16, *cells, url.clone()));
            }
            if let Some((hit, action)) = &line.button {
                let button = Rect {
                    x: inner.x + hit.x,
                    y: inner.y + index as u16,
                    ..*hit
                };
                lines.push((button, String::new(), false));
                self.buttons.push((button, action.clone()));
            }
            lines.push((
                Rect {
                    x: inner.x,
                    y: inner.y + index as u16,
                    width: inner.width,
                    height: 1,
                },
                line.text.clone(),
                false,
            ));
        }
        if footer {
            let end = (self.scroll + body_height).min(wrapped.len());
            let label = format!(
                "{}/{} {}{}",
                end,
                wrapped.len(),
                if self.scroll > 0 { "↑" } else { "" },
                if end < wrapped.len() { "↓" } else { "" }
            );
            let label = if inner.width < 5 {
                window::fit("↕", inner.width)
            } else {
                window::fit(&label, inner.width)
            };
            lines.push((
                Rect {
                    x: inner.x,
                    y: inner.y + inner.height - 1,
                    width: inner.width,
                    height: 1,
                },
                label,
                false,
            ));
        }
        self.surface.paint(local, lines, None);
        for (x, y, cells, url) in &self.links {
            for cell in self.surface.frame.rows[usize::from(*y)]
                .cells
                .iter_mut()
                .skip(usize::from(*x))
                .take(usize::from(*cells))
            {
                cell.hyperlink = Some(url.clone());
            }
        }
        self.rect = Some(rect);
        self.paint_key = Some(PaintKey {
            scroll: self.scroll,
            ..key
        });
        Some(rect)
    }
    /// Only the currently presented owner and source revision can offer actions.
    fn current_owner(&self, tree: &crate::tree::Tree) -> Option<crate::tree::Owner> {
        let owner = self.presented_owner(tree)?;
        (self.content_key.as_ref()?.registry_revision == tree.session(owner)?.registry.revision)
            .then_some(owner)
    }

    fn presented_owner(&self, tree: &crate::tree::Tree) -> Option<crate::tree::Owner> {
        let key = self.content_key.as_ref()?;
        let session = tree.session(key.owner)?;
        (session.group.status == crate::controller::SessionStatus::Online
            && crate::controller::tree_popup_target(tree, false).is_some_and(|target| {
                target.owner == key.owner
                    && matches!(&target.node, crate::tree::Node::Native(native) if key.target.as_ref() == Some(native))
            }))
        .then_some(key.owner)
    }
    fn button_hit(
        &self,
        tree: &crate::tree::Tree,
        point: (u16, u16),
        allow_refresh: bool,
    ) -> Option<(crate::tree::Owner, Rect, &metadata::ButtonAction)> {
        let outer = self.rect?;
        if self.paint_key.as_ref()?.scroll != self.scroll {
            return None;
        }
        let owner = self.current_owner(tree)?;
        let (rect, action) = self.buttons.iter().find_map(|(rect, action)| {
            let rect = screen_rect(*rect, outer);
            rect.contains(point.0, point.1).then_some((rect, action))
        })?;
        match action {
            metadata::ButtonAction::Copy(target) => {
                let session = tree.session(owner)?;
                let pane = session
                    .registry
                    .panes
                    .iter()
                    .find(|pane| pane.id == target.pane())?;
                if !target.matches(pane, session.snapshots.get(target.pane())) {
                    return None;
                }
            }
            metadata::ButtonAction::Refresh(Some(target)) if allow_refresh => {
                self.refresh_for_owner(tree, owner, Some(target))?;
            }
            metadata::ButtonAction::Refresh(_) => return None,
        }
        Some((owner, rect, action))
    }

    /// Capture the available button under a primary press without dispatching it.
    pub(crate) fn button_at(
        &self,
        tree: &crate::tree::Tree,
        point: (u16, u16),
        allow_refresh: bool,
    ) -> Option<ButtonGesture> {
        let (owner, rect, action) = self.button_hit(tree, point, allow_refresh)?;
        Some(ButtonGesture {
            owner,
            rect,
            action: action.clone(),
        })
    }

    /// Admit only the original captured button on primary release.
    pub(crate) fn release_button(
        &mut self,
        tree: &crate::tree::Tree,
        point: (u16, u16),
        armed: ButtonGesture,
        allow_refresh: bool,
    ) -> Option<ButtonAction> {
        let (owner, rect, action) = self.button_hit(tree, point, allow_refresh)?;
        if owner != armed.owner || rect != armed.rect || action != &armed.action {
            return None;
        }
        match armed.action {
            metadata::ButtonAction::Copy(target) => Some(ButtonAction::Copy { owner, target }),
            metadata::ButtonAction::Refresh(target) => {
                let target = target?;
                self.refresh_pending = Some((owner, target.clone()));
                Some(ButtonAction::Refresh { owner, target })
            }
        }
    }
    /// A queued gesture cannot outlive its visible owner or metadata source.
    pub(crate) fn shows_copy(
        &self,
        tree: &crate::tree::Tree,
        owner: crate::tree::Owner,
        target: &metadata::IdentityCopy,
    ) -> bool {
        self.current_owner(tree) == Some(owner)
            && self
                .paint_key
                .as_ref()
                .is_some_and(|key| key.scroll == self.scroll)
            && self.buttons.iter().any(|(_, action)| {
                matches!(action, metadata::ButtonAction::Copy(visible) if visible == target)
            })
    }
    fn refresh_for_owner(
        &self,
        tree: &crate::tree::Tree,
        owner: crate::tree::Owner,
        exact: Option<&CiRefreshTarget>,
    ) -> Option<&CiRefreshTarget> {
        let session = tree.session(owner)?;
        let mut targets = self
            .content
            .as_ref()?
            .rows
            .iter()
            .filter_map(Paragraph::refresh_target)
            .filter(|target| exact.is_none_or(|exact| *target == exact));
        let target = targets.next()?;
        if targets.next().is_some() {
            return None;
        }
        let current = session
            .registry
            .panes
            .iter()
            .find(|pane| pane.id == target.pane_id)?
            .project
            .as_ref()?;
        if !crate::ci::matches_target(current, target) {
            return None;
        }
        if self
            .refresh_pending
            .as_ref()
            .is_some_and(|(pending_owner, pending)| *pending_owner == owner && pending == target)
        {
            return None;
        }
        Some(target)
    }
    pub(crate) fn refresh_available(&self, tree: &crate::tree::Tree) -> bool {
        // Registry updates precede popup painting; unrelated revisions must not
        // toggle hints. Actual dispatch still requires the current painted source.
        self.presented_owner(tree)
            .and_then(|owner| self.refresh_for_owner(tree, owner, None))
            .is_some()
    }
    /// Admit keyboard refresh for an unambiguous current source.
    pub(crate) fn refresh_at(
        &mut self,
        tree: &crate::tree::Tree,
    ) -> Option<(crate::tree::Owner, CiRefreshTarget)> {
        let owner = self.current_owner(tree)?;
        let result = (owner, self.refresh_for_owner(tree, owner, None)?.clone());
        self.refresh_pending = Some(result.clone());
        Some(result)
    }
    /// A command receipt is not provider completion. Release only its exact
    /// pending action; actual Loading metadata continues to disable the button.
    pub(crate) fn refresh_receipt(
        &mut self,
        owner: crate::tree::Owner,
        target: &CiRefreshTarget,
        known: bool,
    ) {
        if known
            && self
                .refresh_pending
                .as_ref()
                .is_some_and(|(pending_owner, pending)| {
                    *pending_owner == owner && pending == target
                })
        {
            self.refresh_pending = None;
        }
    }
    /// Screen-space opaque text body, leaving the rim and side padding free
    /// for the joined graphical contour.
    pub(crate) fn body_rect(&self) -> Option<Rect> {
        let outer = self.rect?;
        let inner = content_rect(self.surface.frame.size);
        Some(Rect {
            x: outer.x + inner.x,
            y: outer.y + inner.y,
            ..inner
        })
    }

    pub(crate) fn apply_theme(&mut self, theme: &Theme, palette: &ProjectPalette) {
        self.foregrounds.clear();
        let muted = theme.ink(Role::Muted, false);
        let roles_len = self.roles.len();
        for project in &self.projects {
            let (role, foreground) = palette.ink(project.slot, muted);
            self.roles.push(RoleSpan {
                rect: project.rect,
                role,
            });
            self.foregrounds.push(ForegroundSpan {
                rect: project.rect,
                foreground,
            });
        }
        self.surface.apply_theme_with_colors(
            theme,
            Role::Panel,
            &self.roles,
            &self.foregrounds,
            &[],
        );
        self.roles.truncate(roles_len);
    }

    /// Paint the themed card's visible controls. Material placement uses frame-local bounds.
    pub(crate) fn paint_buttons(
        &mut self,
        theme: &Theme,
        pointer: Option<(u16, u16)>,
        armed: Option<&ButtonGesture>,
        allow_refresh: bool,
        mut material: impl FnMut(&mut bkpr_protocol::Frame, Rect, ButtonState) -> bool,
    ) {
        let Some((outer, key)) = self.rect.zip(self.content_key.as_ref()) else {
            return;
        };
        let frame = &mut self.surface.frame;
        for (rect, action) in &self.buttons {
            let screen_rect = screen_rect(*rect, outer);
            let interactive = match action {
                metadata::ButtonAction::Copy(_) => true,
                metadata::ButtonAction::Refresh(Some(target)) => {
                    allow_refresh
                        && !self
                            .refresh_pending
                            .as_ref()
                            .is_some_and(|(owner, pending)| {
                                *owner == key.owner && pending == target
                            })
                }
                metadata::ButtonAction::Refresh(None) => false,
            };
            let state = if interactive {
                ButtonState::at(
                    screen_rect,
                    pointer,
                    armed.is_some_and(|gesture| {
                        gesture.owner == key.owner
                            && gesture.rect == screen_rect
                            && &gesture.action == action
                    }),
                )
            } else {
                ButtonState::Disabled
            };
            let graphical = interactive && material(frame, *rect, state);
            let ink = theme.style(if interactive {
                Role::Accent
            } else {
                Role::Muted
            });
            action.button().paint(frame, *rect, ink, state, graphical);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::{PaneInfo, PaneStatus};

    fn pane(id: &str, window: &str) -> PaneInfo {
        PaneInfo {
            id: id.into(),
            workspace_id: Some("work".into()),
            window_id: Some(window.into()),
            title: id.into(),
            status: PaneStatus::Running,
            exit_code: None,
            cwd: "/fixture".into(),
            foreground_cwd: None,
            harness: None,
            harness_status: None,
            project: None,
            home: "/fixture".into(),
            isolated_environment: true,
            harness_status_changed_at_ms: None,
        }
    }

    fn registry() -> RegistrySnapshot {
        RegistrySnapshot {
            graphical_panes: Vec::new(),
            chat_panes: Vec::new(),
            revision: 1,
            workspaces: vec![bkpr_protocol::Workspace {
                id: "work".into(),
                name: "Work".into(),
                revision: 1,
                windows: vec![bkpr_protocol::Window {
                    id: "one".into(),
                    name: "One".into(),
                    revision: 1,
                    layout: None,
                }],
            }],
            panes: vec![pane("terminal", "one")],
        }
    }

    #[test]
    fn pane_and_group_popovers_resolve_the_exact_host_project_mapping() {
        use crate::controller::{Controller, SessionGroup, SessionStatus};
        use crate::project_colors::ProjectHost;
        use crate::tree::{Node, Owner, Session, Target, Tree};
        use std::sync::Arc;
        let mut registry = registry();
        registry.panes[0].project = Some(crate::ci::tests::project());
        let state = Controller::new(&registry);
        let registry = Arc::new(registry);
        let local = Owner {
            slot: 0,
            generation: 1,
        };
        let remote = Owner {
            slot: 1,
            generation: 7,
        };
        let session = |owner, project_host| {
            Arc::new(Session {
                owner,
                can_stop: true,
                project_host,
                group: SessionGroup {
                    name: "Session".into(),
                    host: None,
                    status: SessionStatus::Online,
                    detail: String::new(),
                },
                registry: Arc::clone(&registry),
                rows: state.sidebar.rows.clone().into(),
                workspace: state.workspace.clone(),
                window: state.window.clone(),
                focused: state.focused.clone(),
                snapshots: Default::default(),
                statuses: Default::default(),
                history: Default::default(),
            })
        };
        let mut tree = Tree::new();
        tree.reconcile(
            vec![
                session(local, ProjectHost::Local),
                session(
                    remote,
                    ProjectHost::Remote {
                        destination: "builder".into(),
                        ssh_config: None,
                    },
                ),
            ],
            local,
        );
        let screen = Size {
            cols: 120,
            rows: 40,
            cell_width: 8,
            cell_height: 16,
        };
        let mut popup = Popover::new(screen);
        for native in [
            SidebarTarget::Pane {
                workspace: "work".into(),
                pane: "terminal".into(),
            },
            SidebarTarget::Workspace("work".into()),
            SidebarTarget::Window {
                workspace: "work".into(),
                window: "one".into(),
            },
        ] {
            let target = Target {
                owner: remote,
                node: Node::Native(native),
            };
            popup
                .paint_tree(&tree, Some(&target), 3..4, 28, screen)
                .unwrap();
            assert!(!popup.projects.is_empty());
            assert!(popup.projects.iter().all(|span| span.slot == Some(1)));
        }
    }
    #[test]
    fn a_chat_row_lists_only_its_own_workspace_attention() {
        use crate::controller::{Controller, SessionGroup, SessionStatus};
        use crate::tree::{
            ChannelAttention, ChatCatalog, ChatLine, ChatLines, Node, Owner, Session, Target, Tree,
        };
        use std::sync::Arc;
        let owner = |slot| Owner {
            slot,
            generation: 1,
        };
        let mut registry = registry();
        registry.chat_panes.push(bkpr_protocol::ChatPaneInfo {
            id: "chat".into(),
            workspace_id: "work".into(),
            window_id: "one".into(),
        });
        let state = Controller::new(&registry);
        let registry = Arc::new(registry);
        let session = |owner| {
            Arc::new(Session {
                owner,
                can_stop: true,
                project_host: Default::default(),
                group: SessionGroup {
                    name: "Session".into(),
                    host: None,
                    status: SessionStatus::Online,
                    detail: String::new(),
                },
                registry: Arc::clone(&registry),
                rows: state.sidebar.rows.clone().into(),
                workspace: None,
                window: None,
                focused: None,
                snapshots: Default::default(),
                statuses: Default::default(),
                history: Default::default(),
            })
        };
        let mut tree = Tree::new();
        tree.reconcile(vec![session(owner(0)), session(owner(1))], owner(0));
        let screen = Size {
            cols: 120,
            rows: 40,
            cell_width: 8,
            cell_height: 16,
        };
        let target = |workspace: &str, pane: &str| Target {
            owner: owner(0),
            node: Node::Native(SidebarTarget::Pane {
                workspace: workspace.into(),
                pane: pane.into(),
            }),
        };
        let chat = target("work", "chat");
        let mut popup = Popover::new(screen);
        fn body(popup: &Popover, outer: Rect) -> Vec<String> {
            let body = popup.body_rect().unwrap();
            popup.surface.frame.rows[usize::from(body.y - outer.y)..][..usize::from(body.height)]
                .iter()
                .map(|row| {
                    row.cells[usize::from(body.x - outer.x)..][..usize::from(body.width)]
                        .iter()
                        .map(|cell| cell.text.as_str())
                        .collect::<String>()
                        .trim_end()
                        .to_owned()
                })
                .collect()
        }
        let paint = |popup: &mut Popover, tree: &Tree, sidebar, screen| {
            let outer = popup
                .paint_tree(tree, Some(&chat), 3..4, sidebar, screen)
                .expect("the chat row has a popup");
            body(popup, outer)
        };
        let lines = |channels: &[(&str, u32)]| ChatLines {
            catalog: ChatCatalog::Ready,
            workspaces: [(
                "work".to_owned(),
                ChatLine {
                    channels: channels
                        .iter()
                        .map(|(name, posts)| ChannelAttention {
                            name: (*name).into(),
                            posts: (*posts != 0).then_some(*posts),
                            questions: 0,
                        })
                        .collect(),
                    ..Default::default()
                },
            )]
            .into(),
        };

        assert_eq!(
            paint(&mut popup, &tree, 24, screen)[1],
            "Loading channels…",
            "nothing arrived yet"
        );
        tree.set_chat_lines(owner(1), lines(&[("#foreign", 4)]));
        assert_eq!(paint(&mut popup, &tree, 24, screen)[1], "Loading channels…");

        tree.set_chat_lines(owner(0), lines(&[("#desk", 2), ("#review", 12)]));
        let rows = paint(&mut popup, &tree, 24, screen);
        assert!(rows[0].ends_with(" 2 channels"), "{rows:?}");
        assert_eq!(rows[1], "14 posts need attention");
        assert_eq!(rows[2], "");
        assert!(rows[3].starts_with("#desk ") && rows[3].ends_with(" 2"));
        assert!(rows[4].starts_with("#review ") && rows[4].ends_with(" 12"));
        assert_eq!(rows[3].len(), rows[4].len(), "counts share a right edge");
        let count = popup.roles.iter().rfind(|span| span.role == Role::Warning);
        assert_eq!(count.unwrap().rect.width, 2);

        // The same revision keeps its content; a new one replaces it.
        let kept = popup.content.as_ref().unwrap().rows.as_ptr();
        paint(&mut popup, &tree, 24, screen);
        assert_eq!(popup.content.as_ref().unwrap().rows.as_ptr(), kept);

        for (channels, summary, last) in [
            (&[("#desk", 1)][..], "1 post needs attention", "1"),
            (&[("#desk", 3)], "3 posts need attention", "3"),
            (&[("#desk", 0)], "1 channel needs attention", "uncounted"),
            (
                &[("#desk", 3), ("#team", 0)],
                "2 channels need attention",
                "uncounted",
            ),
        ] {
            tree.set_chat_lines(owner(0), lines(channels));
            let rows = paint(&mut popup, &tree, 24, screen);
            assert_eq!(rows[1], summary);
            assert!(rows.last().unwrap().ends_with(last), "{rows:?}");
        }

        // A narrow card shortens the name and keeps the count.
        tree.set_chat_lines(
            owner(0),
            lines(&[("#a-rather-long-channel-name", 12), ("#desk", 0)]),
        );
        let narrow = Size { cols: 48, ..screen };
        let rows = paint(&mut popup, &tree, 24, narrow);
        assert!(!rows[0].contains("channe"), "a clipped heading: {rows:?}");
        let long = rows.iter().find(|row| row.starts_with("#a-")).unwrap();
        assert!(long.contains('…') && long.ends_with(" 12"), "{long}");
        assert!(rows.iter().any(|row| row.ends_with("uncounted")));

        // Seven body cells still hold a whole count, but not "uncounted".
        tree.set_chat_lines(
            owner(0),
            lines(&[("#review", 1234), ("#team", 1_234_567), ("#desk", 0)]),
        );
        let rows = paint(&mut popup, &tree, 24, Size { cols: 35, ..screen });
        let tail = &rows[rows.len() - 3..];
        assert_eq!(tail, ["#… 1234", "#team …", "#desk …"]);

        // A total wider than the body is elided, never split.
        tree.set_chat_lines(owner(0), lines(&[("#review", 1234)]));
        for (cols, total) in [(32, "1234"), (31, "…")] {
            let rows = paint(&mut popup, &tree, 24, Size { cols, ..screen });
            assert!(rows.iter().any(|row| row == total), "{rows:?}");
            assert!(rows.last().unwrap().ends_with("… …"), "{rows:?}");
        }

        // Without room beside the sidebar, both chat rows stay visible.
        for anchor in [3..5, 10..12] {
            let tiny = Size {
                cols: 30,
                rows: 14,
                ..screen
            };
            let outer = popup
                .paint_tree(&tree, Some(&chat), anchor.clone(), 28, tiny)
                .unwrap();
            assert!(outer.y >= anchor.end || outer.y + outer.height <= anchor.start);
        }

        tree.set_chat_lines(
            owner(0),
            ChatLines {
                catalog: ChatCatalog::Ready,
                ..Default::default()
            },
        );
        assert_eq!(paint(&mut popup, &tree, 24, screen)[1], "No channels");
        tree.set_chat_lines(owner(0), lines(&[]));
        assert_eq!(
            paint(&mut popup, &tree, 24, screen)[1],
            "Nothing needs attention"
        );
        tree.set_chat_lines(
            owner(0),
            ChatLines {
                catalog: ChatCatalog::Unavailable("stream closed".into()),
                ..Default::default()
            },
        );
        let rows = paint(&mut popup, &tree, 24, screen);
        assert_eq!(rows[1..], ["Channels unavailable", "stream closed"]);

        for stale in [target("other", "chat"), target("work", "closed-chat")] {
            assert!(
                popup
                    .paint_tree(&tree, Some(&stale), 3..4, 24, screen)
                    .is_none()
            );
        }
    }
    #[test]
    fn unified_popup_uses_owner_generation_and_session_authority() {
        use crate::controller::{Controller, SessionGroup, SessionStatus};
        use crate::tree::{Node, Owner, Session, Target, Tree};
        use std::sync::Arc;
        let screen = Size {
            cols: 120,
            rows: 40,
            cell_width: 9,
            cell_height: 18,
        };
        let mut popup = Popover::new(screen);
        let mut tree = Tree::new();
        for generation in [1, 2] {
            let owner = Owner {
                slot: 0,
                generation,
            };
            let title = format!("owner-{generation}-pane");
            let mut registry = registry();
            registry.panes[0].title = title.clone();
            let state = Controller::new(&registry);
            let group = SessionGroup {
                name: format!("owner-{generation}-session"),
                host: (generation == 2).then(|| "remote.example".into()),
                status: SessionStatus::Online,
                detail: format!("owner-{generation}-detail"),
            };
            let session = Arc::new(Session {
                owner,
                can_stop: true,
                project_host: Default::default(),
                group,
                registry: Arc::new(registry),
                rows: state.sidebar.rows.clone().into(),
                workspace: state.workspace,
                window: state.window,
                focused: state.focused,
                snapshots: Arc::new(std::collections::HashMap::from([(
                    "terminal".into(),
                    snapshot(),
                )])),
                statuses: Default::default(),
                history: Default::default(),
            });
            tree.reconcile(vec![session], owner);
            let target = Target {
                owner,
                node: Node::Native(SidebarTarget::Pane {
                    workspace: "work".into(),
                    pane: "terminal".into(),
                }),
            };
            assert!(
                popup
                    .paint_tree(&tree, Some(&target), 3..4, 38, screen)
                    .is_some()
            );
            let rows = &popup.content.as_ref().unwrap().rows;
            assert!(rows.iter().any(|row| row.text.contains(&title)));
        }
        let session_target = Target {
            owner: Owner {
                slot: 0,
                generation: 2,
            },
            node: Node::Session,
        };
        assert!(
            popup
                .paint_tree(&tree, Some(&session_target), 2..3, 38, screen)
                .is_some()
        );
        let rows = &popup.content.as_ref().unwrap().rows;
        assert!(rows.iter().any(|row| row.text == "owner-2-detail"));
        assert!(!rows.iter().any(|row| row.text.contains("owner-2-pane")));
        let stale = Target {
            owner: Owner {
                slot: 0,
                generation: 1,
            },
            node: Node::Session,
        };
        assert!(
            popup
                .paint_tree(&tree, Some(&stale), 2..3, 38, screen)
                .is_none()
        );
    }

    fn snapshot() -> PaneSnapshot {
        PaneSnapshot {
            pane_id: "terminal".into(),
            pid: Some(41),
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
            program_identity: Some(bkpr_protocol::ProcessIdentity {
                pid: 41,
                birth: "birth".into(),
            }),
            events: Vec::new(),
            event_sequence: 0,
            size_owner: None,
            lease_generation: 0,
            color_overrides: None,
            views: Vec::new(),
            clipboard: None,
            clipboard_pending: false,
            capabilities: bkpr_protocol::PaneCapabilities {
                sixel: false,
                normalized_frames: false,
                native_mouse_reporting: false,
                clipboard_timeout_ms: 0,
                view_timeout_ms: 0,
                poll_wait_max_ms: 0,
                row_deltas: false,
                scene_encodings: Vec::new(),
            },
            selection: None,
            search: None,
        }
    }

    #[test]
    fn workspace_qualification_rejects_foreign_or_stale_panes() {
        let registry = RegistrySnapshot {
            graphical_panes: Vec::new(),
            chat_panes: Vec::new(),
            revision: 1,
            panes: vec![],
            workspaces: vec![bkpr_protocol::Workspace {
                id: "one".into(),
                name: "One".into(),
                revision: 1,
                windows: vec![bkpr_protocol::Window {
                    id: "window".into(),
                    name: "Window".into(),
                    revision: 1,
                    layout: Some(bkpr_protocol::LayoutNode::Leaf {
                        pane_id: "gone".into(),
                    }),
                }],
            }],
        };
        assert!(
            build_content(
                &registry,
                &SidebarTarget::Workspace("one".into()),
                &ProjectSlots::default(),
                |_| None,
            )
            .is_some()
        );
        assert!(
            build_content(
                &registry,
                &SidebarTarget::Pane {
                    workspace: "one".into(),
                    pane: "gone".into()
                },
                &ProjectSlots::default(),
                |_| None
            )
            .is_none()
        );
        assert!(
            build_content(
                &registry,
                &SidebarTarget::Workspace("gone".into()),
                &ProjectSlots::default(),
                |_| None,
            )
            .is_none()
        );
    }

    #[test]
    fn window_metadata_excludes_other_windows_in_the_same_workspace() {
        let registry = RegistrySnapshot {
            graphical_panes: Vec::new(),
            chat_panes: Vec::new(),
            revision: 1,
            workspaces: vec![bkpr_protocol::Workspace {
                id: "work".into(),
                name: "Work".into(),
                revision: 1,
                windows: ["one", "two"]
                    .into_iter()
                    .map(|id| bkpr_protocol::Window {
                        id: id.into(),
                        name: id.into(),
                        revision: 1,
                        layout: None,
                    })
                    .collect(),
            }],
            panes: vec![pane("first", "one"), pane("second", "two")],
        };
        let observed = std::cell::RefCell::new(Vec::new());
        let target = SidebarTarget::Window {
            workspace: "work".into(),
            window: "two".into(),
        };
        let content = build_content(&registry, &target, &ProjectSlots::default(), |pane| {
            observed.borrow_mut().push(pane.to_owned());
            None
        })
        .unwrap();
        assert_eq!(content.rows[0].text, "two");
        assert!(content.rows.iter().any(|row| row.text == "second"));
        assert!(!content.rows.iter().any(|row| row.text.contains("first")));
        assert_eq!(*observed.borrow(), ["second"]);
        assert!(
            build_content(
                &registry,
                &SidebarTarget::Window {
                    workspace: "work".into(),
                    window: "gone".into(),
                },
                &ProjectSlots::default(),
                |_| None
            )
            .is_none()
        );
    }

    #[test]
    fn pane_metadata_shares_finder_groups_and_rejects_foreign_snapshot_authority() {
        let mut registry = registry();
        registry.panes[0].harness = Some(bkpr_protocol::HarnessInfo {
            kind: bkpr_protocol::HarnessKind::Codex,
            pid: 41,
            birth: "birth".into(),
            cwd: "/fixture".into(),
            managed: Some(bkpr_protocol::ManagedHarness {
                launch_id: "fixture-launch".into(),
                conversation: None,
                error: None,
                first_prompt_submitted_at_ms: None,
                model: Some(std::sync::Arc::new(bkpr_protocol::HarnessModel {
                    kind: bkpr_protocol::HarnessModelKind::LastUsed,
                    id: "adapter/code/model-2026-12-30".into(),
                    provider: None,
                    label: Some("Example model".into()),
                })),
            }),
            launch_selector: None,
            durable_integration: Some(false),
            integration_resolved: true,
        });
        let target = SidebarTarget::Pane {
            workspace: "work".into(),
            pane: "terminal".into(),
        };
        let mut snapshot = snapshot();
        snapshot.error = Some("Current engine error".into());
        let popup = build_content(&registry, &target, &ProjectSlots::default(), |_| {
            Some(&snapshot)
        })
        .unwrap();
        let finder = metadata::content(&registry.panes[0], &registry, Some(&snapshot), false, None);
        assert_eq!(
            popup
                .rows
                .iter()
                .map(|row| (&row.text, row.role))
                .collect::<Vec<_>>(),
            finder
                .iter()
                .map(|row| (&row.text, row.role))
                .collect::<Vec<_>>(),
        );
        assert!(popup.rows.iter().any(|row| row.text.contains("Codex")));
        assert!(
            popup
                .rows
                .iter()
                .any(|row| row.text == "Last used model: Example model")
        );
        assert!(
            popup
                .rows
                .iter()
                .any(|row| row.text == "Model ID: adapter/code/model-2026-12-30")
        );
        assert!(
            popup
                .rows
                .iter()
                .any(|row| row.role == Role::Error && row.text.contains("engine error"))
        );
        snapshot.pane_id = "foreign".into();
        let popup = build_content(&registry, &target, &ProjectSlots::default(), |_| {
            Some(&snapshot)
        })
        .unwrap();
        assert!(!popup.rows.iter().any(|row| row.text.contains("Codex")
            || row.text.contains("engine error")
            || row.text.contains("Example model")));
        snapshot.pane_id = "terminal".into();
        snapshot.program_identity.as_mut().unwrap().birth = "previous".into();
        let popup = build_content(&registry, &target, &ProjectSlots::default(), |_| {
            Some(&snapshot)
        })
        .unwrap();
        assert!(
            !popup
                .rows
                .iter()
                .any(|row| row.text.contains("Codex") || row.text.contains("Example model"))
        );
    }

    #[test]
    fn held_error_changes_invalidate_paint_and_tiny_geometry_stays_inside_outer() {
        let registry = registry();
        let target = SidebarTarget::Pane {
            workspace: "work".into(),
            pane: "terminal".into(),
        };
        let screen = Size {
            cols: 100,
            rows: 40,
            cell_width: 8,
            cell_height: 16,
        };
        let mut snapshot = snapshot();
        let mut popup = Popover::new(screen);
        popup
            .paint_owned(
                Source {
                    owner: crate::tree::Owner {
                        slot: 0,
                        generation: 1,
                    },
                    registry: &registry,
                    projects: &ProjectSlots::default(),
                },
                Some(&target),
                2..3,
                24,
                screen,
                |_| Some(&snapshot),
            )
            .unwrap();
        snapshot.error = Some("Connection failed".into());
        popup
            .paint_owned(
                Source {
                    owner: crate::tree::Owner {
                        slot: 0,
                        generation: 1,
                    },
                    registry: &registry,
                    projects: &ProjectSlots::default(),
                },
                Some(&target),
                2..3,
                24,
                screen,
                |_| Some(&snapshot),
            )
            .unwrap();
        let text = popup
            .surface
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
        assert!(text.contains("Connection failed"));
        for (cols, rows, anchor) in [(1, 3, 1), (2, 4, 0), (5, 2, 0), (24, 8, 2)] {
            let screen = Size {
                cols,
                rows,
                ..screen
            };
            let outer = popup
                .paint_owned(
                    Source {
                        owner: crate::tree::Owner {
                            slot: 0,
                            generation: 1,
                        },
                        registry: &registry,
                        projects: &ProjectSlots::default(),
                    },
                    Some(&target),
                    anchor..anchor + 1,
                    cols,
                    screen,
                    |_| Some(&snapshot),
                )
                .unwrap();
            let body = popup.body_rect().unwrap();
            assert_eq!(popup.surface.frame.size.cols, outer.width);
            assert_eq!(popup.surface.frame.size.rows, outer.height);
            assert!(body.x >= outer.x && body.y >= outer.y);
            assert!(body.x + body.width <= outer.x + outer.width);
            assert!(body.y + body.height <= outer.y + outer.height);
            assert!(outer.x + outer.width <= screen.cols && outer.y + outer.height <= screen.rows);
        }
        popup.hide();
        assert!(popup.body_rect().is_none());
    }

    #[test]
    fn canonical_project_groups_deduplicate_subdirectories_but_keep_worktree_freshness() {
        use bkpr_protocol::{ChangeSummary, ProjectSnapshot, ProjectState, RepositoryInfo};
        let project = |cwd: &str, root: &str, state| ProjectSnapshot {
            ci: None,
            cwd: cwd.into(),
            state,
            error: None,
            repository: Some(RepositoryInfo {
                name: "same-project".into(),
                root: root.into(),
                common_dir: "/repo/.git".into(),
                git_dir: format!("{root}/.git").into(),
                branch: Some(root.into()),
                head_sha: Some("abcdef".into()),
                staged: ChangeSummary::default(),
                unstaged: ChangeSummary::default(),
                untracked_files: 0,
                base_ref: None,
                base_sha: None,
                committed: None,
            }),
        };
        let mut registry = registry();
        registry.panes[0].project = Some(project("/tree/a", "/tree/a", ProjectState::Ready));
        let mut duplicate = pane("duplicate", "one");
        duplicate.project = Some(project("/tree/a/subdir", "/tree/a", ProjectState::Ready));
        let mut other = pane("other", "one");
        other.project = Some(project("/tree/b", "/tree/b", ProjectState::Loading));
        registry.panes.extend([duplicate, other]);
        let content = build_content(
            &registry,
            &SidebarTarget::Workspace("work".into()),
            &ProjectSlots::default(),
            |_| None,
        )
        .unwrap();
        assert_eq!(
            content
                .rows
                .iter()
                .filter(|row| row.text == "same-project")
                .count(),
            1
        );
        assert_eq!(
            content
                .rows
                .iter()
                .filter(|row| row.text.starts_with("Worktree · "))
                .count(),
            2
        );
        registry
            .panes
            .last_mut()
            .unwrap()
            .project
            .as_mut()
            .unwrap()
            .state = ProjectState::Ready;
        let refreshed = build_content(
            &registry,
            &SidebarTarget::Workspace("work".into()),
            &ProjectSlots::default(),
            |_| None,
        )
        .unwrap();
        assert_eq!(content.rows.len(), refreshed.rows.len());
        assert_eq!(
            content
                .rows
                .iter()
                .zip(&refreshed.rows)
                .filter(|(loading, ready)| loading.text != ready.text)
                .count(),
            1,
            "one worktree's freshness changes without replacing other worktree facts"
        );
    }
    #[test]
    fn beside_popup_aligns_its_first_content_row_and_keeps_tiny_anchor_visible() {
        let registry = registry();
        let target = SidebarTarget::Pane {
            workspace: "work".into(),
            pane: "terminal".into(),
        };
        let screen = Size {
            cols: 100,
            rows: 40,
            cell_width: 9,
            cell_height: 18,
        };
        let mut popup = Popover::new(screen);
        for anchor in [2, 7, 12] {
            let outer = popup
                .paint_owned(
                    Source {
                        owner: crate::tree::Owner {
                            slot: 0,
                            generation: 1,
                        },
                        registry: &registry,
                        projects: &ProjectSlots::default(),
                    },
                    Some(&target),
                    anchor..anchor + 1,
                    24,
                    screen,
                    |_| None,
                )
                .unwrap();
            assert_eq!(popup.body_rect().unwrap().y, anchor);
            assert!(outer.y + outer.height <= screen.rows);
        }
        let tiny = Size {
            cols: 3,
            rows: 6,
            ..screen
        };
        let outer = popup
            .paint_owned(
                Source {
                    owner: crate::tree::Owner {
                        slot: 0,
                        generation: 1,
                    },
                    registry: &registry,
                    projects: &ProjectSlots::default(),
                },
                Some(&target),
                3..4,
                3,
                tiny,
                |_| None,
            )
            .unwrap();
        assert!(outer.y > 3 || outer.y + outer.height <= 3);
    }
    #[test]
    fn rim_changes_preserve_content_and_add_no_title() {
        let registry = registry();
        let target = SidebarTarget::Pane {
            workspace: "work".into(),
            pane: "terminal".into(),
        };
        let screen = Size {
            cols: 100,
            rows: 40,
            cell_width: 9,
            cell_height: 18,
        };
        let mut popup = Popover::new(screen);
        let mut original_content = None;
        for rim in [
            Some(PopupRim::Outline),
            Some(PopupRim::Fill),
            None,
            Some(PopupRim::Outline),
        ] {
            popup.set_rim(rim);
            popup
                .paint_owned(
                    Source {
                        owner: crate::tree::Owner {
                            slot: 0,
                            generation: 1,
                        },
                        registry: &registry,
                        projects: &ProjectSlots::default(),
                    },
                    Some(&target),
                    4..5,
                    24,
                    screen,
                    |_| None,
                )
                .unwrap();
            let frame = &popup.surface.frame;
            let top = &frame.rows[0].cells;
            if rim == Some(PopupRim::Outline) {
                assert_eq!(top[0].text, "╭");
                assert_eq!(top.last().unwrap().text, "╮");
                assert_eq!(frame.rows.last().unwrap().cells[0].text, "╰");
            } else {
                assert!(frame.rows.iter().all(|row| row.cells[0].text == " "));
                assert!(
                    frame
                        .rows
                        .last()
                        .unwrap()
                        .cells
                        .iter()
                        .all(|cell| cell.text == " ")
                );
            }
            let edge = if rim == Some(PopupRim::Outline) {
                "─"
            } else {
                " "
            };
            assert!(top[1..top.len() - 1].iter().all(|cell| cell.text == edge));
            let content = frame.rows[1..frame.rows.len() - 1]
                .iter()
                .map(|row| {
                    row.cells[1..row.cells.len() - 1]
                        .iter()
                        .map(|cell| cell.text.as_str())
                        .collect::<String>()
                })
                .collect::<Vec<_>>();
            if let Some(original) = &original_content {
                assert_eq!(&content, original);
            } else {
                original_content = Some(content);
            }
        }
    }
    #[test]
    fn ci_refresh_and_links_follow_exact_painted_owner_source_and_revision() {
        use crate::controller::{Controller, SessionGroup, SessionStatus};
        use crate::tree::{Node, Owner, Session, Target, Tree};
        use std::sync::Arc;
        let screen = Size {
            cols: 120,
            rows: 40,
            cell_width: 9,
            cell_height: 18,
        };
        let owner = Owner {
            slot: 3,
            generation: 7,
        };
        let target = Target {
            owner,
            node: Node::Native(SidebarTarget::Pane {
                workspace: "work".into(),
                pane: "terminal".into(),
            }),
        };
        let mut registry = registry();
        registry.panes[0].project = Some(crate::ci::tests::project());
        let session = |registry: RegistrySnapshot, owner| {
            let state = Controller::new(&registry);
            Arc::new(Session {
                owner,
                can_stop: true,
                project_host: Default::default(),
                group: SessionGroup {
                    name: "Exact owner".into(),
                    host: None,
                    status: SessionStatus::Online,
                    detail: String::new(),
                },
                registry: Arc::new(registry),
                rows: state.sidebar.rows.clone().into(),
                workspace: state.workspace,
                window: state.window,
                focused: state.focused,
                snapshots: Default::default(),
                statuses: Default::default(),
                history: Default::default(),
            })
        };
        let mut tree = Tree::new();
        tree.reconcile(vec![session(registry.clone(), owner)], owner);
        tree.hover = Some(target.clone());
        let mut popup = Popover::new(screen);
        popup
            .paint_tree(&tree, Some(&target), 3..4, 28, screen)
            .unwrap();
        popup.scroll_by(i32::MAX);
        let card = popup
            .paint_tree(&tree, Some(&target), 3..4, 28, screen)
            .unwrap();
        let mut button = None;
        popup.paint_buttons(&Theme::default(), None, None, true, |_, rect, state| {
            assert_eq!(state, ButtonState::Idle);
            button = Some(rect);
            false
        });
        let button = button.unwrap();
        let cells = &popup.surface.frame.rows[usize::from(button.y)].cells;
        let cells = &cells[usize::from(button.x)..usize::from(button.x + button.width)];
        assert_eq!(cells.len(), 4);
        assert_eq!(cells[0].text, "[");
        assert_eq!(cells[1].text, "\u{f021}");
        assert_eq!(cells[2].text, " ");
        assert_eq!(cells[3].text, "]");
        let hit = screen_rect(button, card);
        let point = (hit.x, hit.y);
        assert!(popup.button_at(&tree, point, false).is_none());
        popup.paint_buttons(&Theme::default(), Some(point), None, false, |_, _, _| {
            panic!("disabled refresh must not place active material")
        });
        let disabled =
            &popup.surface.frame.rows[usize::from(button.y)].cells[usize::from(button.x)];
        assert!(disabled.style.faint && !disabled.style.inverse);
        let armed = popup.button_at(&tree, point, true).unwrap();
        registry.revision += 1;
        tree.reconcile(vec![session(registry.clone(), owner)], owner);
        tree.hover = Some(target.clone());
        assert!(popup.refresh_available(&tree));
        assert!(popup.refresh_at(&tree).is_none());
        assert!(popup.release_button(&tree, point, armed, true).is_none());
        popup
            .paint_tree(&tree, Some(&target), 3..4, 28, screen)
            .unwrap();
        let armed = popup.button_at(&tree, point, true).unwrap();
        assert!(
            popup
                .release_button(&tree, (card.x, card.y), armed, true)
                .is_none()
        );
        let armed = popup.button_at(&tree, point, true).unwrap();
        assert!(
            popup.refresh_pending.is_none(),
            "press alone cannot admit refresh"
        );
        let Some(ButtonAction::Refresh {
            owner: accepted_owner,
            target: accepted,
        }) = popup.release_button(&tree, point, armed, true)
        else {
            panic!("the exact painted source should refresh on release");
        };
        assert_eq!(accepted_owner, owner);
        assert_eq!(accepted.pane_id, "terminal");
        assert_eq!(accepted.head_sha, "remoteabcdef");
        assert!(popup.button_at(&tree, point, true).is_none());
        // A new URL with unchanged visible check labels must invalidate annotations.
        registry.revision += 1;
        registry.panes[0]
            .project
            .as_mut()
            .unwrap()
            .ci
            .as_mut()
            .unwrap()
            .checks[0]
            .url = Some("https://github.com/owner/repo/actions/runs/99".into());
        tree.reconcile(vec![session(registry.clone(), owner)], owner);
        tree.hover = Some(target.clone());
        assert!(popup.button_at(&tree, point, true).is_none());
        popup
            .paint_tree(&tree, Some(&target), 3..4, 28, screen)
            .unwrap();
        assert!(
            popup
                .surface
                .frame
                .rows
                .iter()
                .flat_map(|row| &row.cells)
                .any(|cell| cell.hyperlink.as_deref()
                    == Some("https://github.com/owner/repo/actions/runs/99"))
        );
        assert!(
            !popup
                .surface
                .frame
                .rows
                .iter()
                .flat_map(|row| &row.cells)
                .any(|cell| cell.hyperlink.as_deref()
                    == Some("https://github.com/owner/repo/actions/runs/7"))
        );
        registry.revision += 1;
        registry.panes[0]
            .project
            .as_mut()
            .unwrap()
            .ci
            .as_mut()
            .unwrap()
            .checks[0]
            .url = Some("javascript:invalid".into());
        tree.reconcile(vec![session(registry.clone(), owner)], owner);
        tree.hover = Some(target.clone());
        popup
            .paint_tree(&tree, Some(&target), 3..4, 28, screen)
            .unwrap();
        assert!(
            !popup
                .surface
                .frame
                .rows
                .iter()
                .flat_map(|row| &row.cells)
                .any(|cell| cell.hyperlink.as_deref()
                    == Some("https://github.com/owner/repo/actions/runs/99"))
        );
        // Same labels and styles, different exact source: old refresh cannot win.
        popup.refresh_receipt(owner, &accepted, true);
        let armed = popup.button_at(&tree, point, true).unwrap();
        registry.revision += 1;
        registry.panes[0].project.as_mut().unwrap().cwd = "/fixture/repo/subdirectory".into();
        tree.reconcile(vec![session(registry.clone(), owner)], owner);
        tree.hover = Some(target.clone());
        assert!(popup.button_at(&tree, point, true).is_none());
        popup
            .paint_tree(&tree, Some(&target), 3..4, 28, screen)
            .unwrap();
        assert!(popup.button_at(&tree, point, true).is_some());
        assert!(popup.release_button(&tree, point, armed, true).is_none());
        let refreshed = popup.refresh_at(&tree).unwrap().1;
        assert_eq!(
            refreshed.cwd,
            std::path::Path::new("/fixture/repo/subdirectory")
        );
        assert_eq!(refreshed.head_sha, "remoteabcdef");
        let replacement = Owner {
            generation: 8,
            ..owner
        };
        tree.reconcile(vec![session(registry, replacement)], replacement);
        assert!(popup.button_at(&tree, point, true).is_none());
        tree.hover = Some(target);
        assert!(popup.refresh_at(&tree).is_none());
    }

    #[test]
    fn workspace_ci_deduplicates_provider_sources_and_requests_but_keeps_local_contexts() {
        let mut registry = registry();
        registry.panes[0].project = Some(crate::ci::tests::project());
        let mut duplicate = registry.panes[0].clone();
        duplicate.id = "duplicate".into();
        duplicate
            .project
            .as_mut()
            .unwrap()
            .repository
            .as_mut()
            .unwrap()
            .root = "/fixture/linked".into();
        registry.panes.push(duplicate);
        let content = build_content(
            &registry,
            &SidebarTarget::Workspace("work".into()),
            &ProjectSlots::default(),
            |_| None,
        )
        .unwrap();
        let text = content
            .rows
            .iter()
            .map(|row| row.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(text.matches("Restore project metadata").count(), 1);
        assert_eq!(text.matches("CI ·").count(), 1);
        assert_eq!(text.matches("Worktree ·").count(), 2);
        assert_eq!(
            content
                .rows
                .iter()
                .filter(|row| row.refresh_target().is_some())
                .count(),
            1
        );
        assert!(!text.contains("unit tests"));
        let ci = registry.panes[1]
            .project
            .as_mut()
            .unwrap()
            .ci
            .as_mut()
            .unwrap();
        ci.head_sha = "otherremote".into();
        let request = ci.change_request.as_mut().unwrap();
        request.number = 43;
        request.url = "https://github.com/owner/repo/pull/43".into();
        let content = build_content(
            &registry,
            &SidebarTarget::Workspace("work".into()),
            &ProjectSlots::default(),
            |_| None,
        )
        .unwrap();
        let text = content
            .rows
            .iter()
            .map(|row| row.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(text.matches("#42").count(), 1);
        assert_eq!(text.matches("#43").count(), 1);
        assert_eq!(text.matches("CI ·").count(), 2);
        assert_eq!(
            content
                .rows
                .iter()
                .filter(|row| row.refresh_target().is_some())
                .count(),
            2
        );
    }
    #[test]
    fn fast_command_receipts_and_known_rejections_release_only_their_exact_pending_action() {
        let screen = Size {
            cols: 100,
            rows: 40,
            cell_width: 9,
            cell_height: 18,
        };
        let mut popup = Popover::new(screen);
        let owner = crate::tree::Owner {
            slot: 0,
            generation: 4,
        };
        let target = crate::ci::target(&crate::ci::tests::project(), "exact-pane").unwrap();
        for _known_outcome in ["queued", "known admission failure"] {
            popup.refresh_pending = Some((owner, target.clone()));
            popup.refresh_receipt(owner, &target, true);
            assert!(popup.refresh_pending.is_none());
        }
        popup.refresh_pending = Some((owner, target.clone()));
        popup.refresh_receipt(owner, &target, false);
        assert!(
            popup.refresh_pending.is_some(),
            "ambiguous dispatch cannot authorize a replay"
        );
        let retired = crate::tree::Owner {
            generation: 3,
            ..owner
        };
        popup.refresh_receipt(retired, &target, true);
        assert!(popup.refresh_pending.is_some());
        let mut wrong_source = target.clone();
        wrong_source.local_head_sha = "another-local-head".into();
        popup.refresh_receipt(owner, &wrong_source, true);
        assert!(popup.refresh_pending.is_some());
        popup.refresh_receipt(owner, &target, true);
        assert!(popup.refresh_pending.is_none());
    }
}
