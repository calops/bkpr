//! One owner-qualified metadata tree. Native sessions supply fully unfolded rows;
//! this model alone owns visible navigation and presentation-local folding.
use crate::controller::{SessionGroup, SessionStatus, SidebarRow, SidebarRowKind, SidebarTarget};
use crate::project_colors::{ProjectColors, ProjectHost, ProjectSlots};
use bkpr_protocol::{PaneSnapshot, RegistrySnapshot};
use bkpr_tui_framework::{
    Navigation, NavigationRow,
    tree_guides::{FocusEdge, Prefix},
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Owner {
    pub slot: usize,
    pub generation: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Node {
    Session,
    Native(SidebarTarget),
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Target {
    pub owner: Owner,
    pub node: Node,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    Session,
    Native(SidebarRowKind),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TreeRow {
    pub target: Option<Target>,
    pub owner: Owner,
    pub parent: Option<Target>,
    pub kind: Kind,
    pub depth: u16,
    pub last_sibling: bool,
    pub continuations: u8,
    parent_row: Option<usize>,
}

impl TreeRow {
    fn branch(&self) -> bool {
        matches!(
            self.kind,
            Kind::Native(
                SidebarRowKind::Workspace { .. }
                    | SidebarRowKind::Window { .. }
                    | SidebarRowKind::Pane { .. }
                    | SidebarRowKind::Graphical { .. }
                    | SidebarRowKind::Chat { .. }
            )
        )
    }

    pub fn icon_column(&self) -> u16 {
        1 + self.prefix().width()
    }

    pub fn content_column(&self) -> u16 {
        self.icon_column() + if self.branch() { 2 } else { 0 }
    }

    pub fn prefix(&self) -> Prefix {
        match self.kind {
            Kind::Native(SidebarRowKind::Spacer) => Prefix::spacer(self.depth, self.continuations),
            Kind::Native(SidebarRowKind::Projects { .. }) => {
                Prefix::secondary(self.depth, self.continuations, true)
            }
            Kind::Native(SidebarRowKind::Detail { .. } | SidebarRowKind::ChatDetail { .. }) => {
                Prefix::secondary(self.depth, self.continuations, false)
            }
            _ => Prefix::node(self.depth, self.continuations, self.last_sibling),
        }
    }
}

impl NavigationRow<Target> for TreeRow {
    fn target(&self) -> Option<&Target> {
        self.target.as_ref()
    }
}

/// Immutable cached metadata only; no endpoint, worker, or native session owner.
#[derive(Clone)]
pub(crate) struct Session {
    pub owner: Owner,
    /// Whether this admitted generation can accept its first session-stop intent.
    pub can_stop: bool,
    pub project_host: ProjectHost,
    pub group: SessionGroup,
    pub registry: Arc<RegistrySnapshot>,
    pub rows: Arc<[SidebarRow]>,
    pub workspace: Option<String>,
    pub window: Option<String>,
    pub focused: Option<String>,
    pub snapshots: Arc<HashMap<String, PaneSnapshot>>,
    pub statuses: Arc<HashMap<String, &'static str>>,
    pub history: Arc<HashMap<String, (u64, u64)>>,
}

/// What a workspace's chat row reports on its second line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ChatLine {
    /// The channel concerned, or empty when several need attention.
    pub channel: String,
    /// Unread attention, when there is any.
    pub attention: Option<String>,
    /// The channels behind `attention`, in channel order.
    pub channels: Vec<ChannelAttention>,
}

/// One channel with unread attention, open questions, or both.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChannelAttention {
    pub name: String,
    /// Zero when no unread post qualified, `None` for uncounted legacy attention.
    pub posts: Option<u32>,
    /// Unanswered forms counted for attention when posted.
    pub questions: u32,
}

/// The posts that need attention across `channels`, unless one is uncounted.
pub(crate) fn attention_posts(channels: &[ChannelAttention]) -> Option<u64> {
    channels
        .iter()
        .map(|channel| channel.posts.map(u64::from))
        .sum()
}

/// Open forms that need attention, independent of unread posts.
pub(crate) fn attention_questions(channels: &[ChannelAttention]) -> u64 {
    channels
        .iter()
        .map(|channel| u64::from(channel.questions))
        .sum()
}

/// Whether one session's channel catalog can be trusted to be complete.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum ChatCatalog {
    #[default]
    Loading,
    Ready,
    /// The reason the catalog stopped updating.
    Unavailable(String),
}

/// One revision of a session's chat lines, by workspace.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ChatLines {
    pub catalog: ChatCatalog,
    pub workspaces: HashMap<String, ChatLine>,
}

#[derive(Default)]
pub(crate) struct Tree {
    navigation: Navigation<Target, TreeRow>,
    sessions: Vec<Arc<Session>>,
    collapsed: HashSet<Target>,
    chat_lines: HashMap<Owner, Arc<ChatLines>>,
    projects: ProjectColors,
    pane_rows: HashMap<Owner, HashMap<String, usize>>,
    session_roots: bool,
}
impl std::ops::Deref for Tree {
    type Target = Navigation<Target, TreeRow>;
    fn deref(&self) -> &Self::Target {
        &self.navigation
    }
}
impl std::ops::DerefMut for Tree {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.navigation
    }
}
impl Tree {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn session(&self, owner: Owner) -> Option<&Arc<Session>> {
        self.sessions.iter().find(|session| session.owner == owner)
    }
    /// Replace the chat lines of every workspace in one session.
    pub fn set_chat_lines(&mut self, owner: Owner, lines: ChatLines) {
        self.chat_lines.insert(owner, Arc::new(lines));
    }
    /// Forget the chat lines of a retired session.
    pub fn clear_chat_lines(&mut self, owner: Owner) {
        self.chat_lines.remove(&owner);
    }
    /// The current chat lines of one session. A new revision is a new allocation.
    pub fn chat_lines(&self, owner: Owner) -> Option<&Arc<ChatLines>> {
        self.chat_lines.get(&owner)
    }
    /// The chat line of the workspace that `row` belongs to.
    pub fn chat_line(&self, row: &TreeRow) -> Option<&ChatLine> {
        let Node::Native(target) = &row.target.as_ref()?.node else {
            return None;
        };
        self.chat_lines
            .get(&row.owner)?
            .workspaces
            .get(target.workspace())
    }

    /// Whether `row` should report unread channels: the workspace's chat row, or
    /// the workspace itself while that row is closed or folded away.
    pub fn channel_attention(&self, row: &TreeRow) -> bool {
        let Some(Target {
            node: Node::Native(target),
            ..
        }) = &row.target
        else {
            return false;
        };
        self.chat_line(row)
            .is_some_and(|line| line.attention.is_some())
            && match row.kind {
                Kind::Native(SidebarRowKind::Chat { .. }) => true,
                Kind::Native(SidebarRowKind::Workspace { .. }) => {
                    !self.chat_row_shown(row.owner, target.workspace())
                }
                _ => false,
            }
    }
    fn chat_row_shown(&self, owner: Owner, workspace: &str) -> bool {
        let Some(session) = self.session(owner) else {
            return false;
        };
        session.registry.chat_panes.iter().any(|pane| {
            pane.workspace_id == workspace
                && self
                    .pane_rows
                    .get(&owner)
                    .is_some_and(|rows| rows.contains_key(&pane.id))
        })
    }
    pub fn sessions_len(&self) -> usize {
        self.sessions.len()
    }
    pub fn project_capacity(&self) -> u32 {
        self.projects.capacity()
    }
    pub fn project_slots(&self, owner: Owner) -> &ProjectSlots {
        self.session(owner).map_or_else(
            || self.projects.empty(),
            |session| self.projects.slots(&session.project_host),
        )
    }
    pub fn visible_guide_edges(
        &self,
        owner: Owner,
        rects: &[(String, bkpr_tui_framework::Rect)],
        branches: &mut Vec<usize>,
    ) -> [Option<FocusEdge>; 3] {
        branches.clear();
        if let Some(rows) = self.pane_rows.get(&owner) {
            branches.extend(rects.iter().filter_map(|(id, _)| rows.get(id).copied()));
        }
        branches.sort_unstable();
        // All projected panes belong to the same window. Their guide spines
        // share a parent; the last pane gives the union of those spans.
        let child = branches.last().copied().or_else(|| {
            if rects.is_empty() {
                return None;
            }
            let session = self.session(owner)?;
            self.rows.iter().position(|row| {
                row.owner == owner
                    && match (&row.kind, row.target.as_ref().map(|target| &target.node)) {
                        (
                            Kind::Native(SidebarRowKind::Window {
                                collapsed: true, ..
                            }),
                            Some(Node::Native(SidebarTarget::Window { workspace, window })),
                        ) => {
                            session.workspace.as_ref() == Some(workspace)
                                && session.window.as_ref() == Some(window)
                        }
                        (
                            Kind::Native(SidebarRowKind::Workspace {
                                collapsed: true, ..
                            }),
                            Some(Node::Native(SidebarTarget::Workspace(workspace))),
                        ) => session.workspace.as_ref() == Some(workspace),
                        _ => false,
                    }
            })
        });
        let mut edges = [None; 3];
        let Some(mut child) = child else { return edges };
        for edge in &mut edges {
            let Some(parent) = self.rows[child].parent_row else {
                break;
            };
            *edge = Some(FocusEdge {
                depth: self.rows[child].depth,
                start: parent + 1,
                end: child,
            });
            child = parent;
        }
        edges
    }

    pub fn reconcile(&mut self, sessions: Vec<Arc<Session>>, active: Owner) {
        let topology_changed = sessions.len() != self.sessions.len()
            || sessions.iter().zip(&self.sessions).any(|(a, b)| {
                a.owner != b.owner
                    || !Arc::ptr_eq(&a.rows, &b.rows)
                    || (a.group.status == SessionStatus::Online)
                        != (b.group.status == SessionStatus::Online)
            });
        let registry_changed = sessions.len() != self.sessions.len()
            || sessions.iter().zip(&self.sessions).any(|(a, b)| {
                a.project_host != b.project_host || !Arc::ptr_eq(&a.registry, &b.registry)
            });
        self.sessions = sessions;
        if topology_changed {
            self.chat_lines
                .retain(|owner, _| self.sessions.iter().any(|session| session.owner == *owner));
        }
        if registry_changed {
            self.projects.reconcile(
                self.sessions
                    .iter()
                    .map(|session| (&session.project_host, &session.registry)),
            );
        }
        if topology_changed {
            self.collapsed.retain(|target| {
                self.sessions.iter().any(|session| {
                    session.owner == target.owner
                        && match &target.node {
                            Node::Session => true,
                            Node::Native(native) => session
                                .rows
                                .iter()
                                .any(|row| row.target.as_ref() == Some(native)),
                        }
                })
            });
            self.rebuild();
        }
        self.follow_active(active);
    }
    pub fn follow_active(&mut self, active: Owner) {
        if !self.active {
            let desired = self.desired(active);
            if self.cursor != desired {
                self.navigation.cursor = desired;
                self.navigation.request_reveal();
            }
        }
        self.repair(active);
    }
    fn desired(&self, owner: Owner) -> Option<Target> {
        let session = self.session(owner)?;
        let native = session.workspace.as_ref().map(|workspace| {
            if let Some(pane) = &session.focused {
                SidebarTarget::Pane {
                    workspace: workspace.clone(),
                    pane: pane.clone(),
                }
            } else if let Some(window) = &session.window {
                SidebarTarget::Window {
                    workspace: workspace.clone(),
                    window: window.clone(),
                }
            } else {
                SidebarTarget::Workspace(workspace.clone())
            }
        });
        let target = native
            .map(|native| Target {
                owner,
                node: Node::Native(native),
            })
            .unwrap_or(Target {
                owner,
                node: Node::Session,
            });
        self.visible_ancestor(target)
    }
    fn contains(&self, target: &Target) -> bool {
        self.rows
            .iter()
            .any(|row| row.target.as_ref() == Some(target))
    }
    fn parent(&self, target: &Target) -> Option<Target> {
        let session = self.session(target.owner)?;
        match &target.node {
            Node::Session => None,
            Node::Native(SidebarTarget::Workspace(_)) => (self.sessions.len() > 1
                || self.session_roots
                || session.group.status != SessionStatus::Online)
                .then_some(Target {
                    owner: target.owner,
                    node: Node::Session,
                }),
            Node::Native(SidebarTarget::Window { workspace, .. }) => Some(Target {
                owner: target.owner,
                node: Node::Native(SidebarTarget::Workspace(workspace.clone())),
            }),
            Node::Native(SidebarTarget::Pane { workspace, pane }) => {
                let window = session
                    .registry
                    .panes
                    .iter()
                    .find(|entry| entry.id == *pane)
                    .and_then(|pane| pane.window_id.as_ref())
                    .or_else(|| {
                        session
                            .registry
                            .graphical_panes
                            .iter()
                            .find(|entry| entry.id == *pane && &entry.workspace_id == workspace)
                            .map(|entry| &entry.window_id)
                    })
                    .or_else(|| {
                        crate::controller::chat_pane(&session.registry, workspace)
                            .filter(|entry| entry.id == *pane)
                            .map(|entry| &entry.window_id)
                    })
                    .and_then(|id| {
                        session
                            .rows
                            .iter()
                            .find_map(|row| match row.target.as_ref() {
                                Some(
                                    target @ SidebarTarget::Window {
                                        workspace: owner,
                                        window,
                                    },
                                ) if owner == workspace && window == id => Some(target),
                                _ => None,
                            })
                    });
                Some(Target {
                    owner: target.owner,
                    node: Node::Native(
                        window
                            .cloned()
                            .unwrap_or_else(|| SidebarTarget::Workspace(workspace.clone())),
                    ),
                })
            }
        }
    }
    fn visible_ancestor(&self, mut target: Target) -> Option<Target> {
        loop {
            if self.contains(&target) {
                return Some(target);
            }
            target = self.parent(&target)?;
        }
    }
    /// Restore captured focus only within the original owner generation.
    /// A retired modal owner must not replace the already repaired selection.
    pub fn restore_focus(&mut self, target: Target) {
        if let Some(target) = self.visible_ancestor(target) {
            self.navigation.select(target);
        }
    }

    fn repair(&mut self, active: Owner) {
        if !self
            .cursor
            .as_ref()
            .is_some_and(|target| self.contains(target))
        {
            self.navigation.cursor = self
                .cursor
                .clone()
                .and_then(|target| self.visible_ancestor(target))
                .or_else(|| {
                    let previous = self.cursor.as_ref()?.owner;
                    let replacement = self
                        .sessions
                        .iter()
                        .find(|session| {
                            session.owner.slot == previous.slot && session.owner != previous
                        })?
                        .owner;
                    // Only the session identity survives reconnect. Never carry
                    // a native identifier across attachment generations.
                    self.visible_ancestor(Target {
                        owner: replacement,
                        node: Node::Session,
                    })
                    .or_else(|| self.desired(replacement))
                })
                .or_else(|| self.desired(active))
                .or_else(|| self.rows.iter().find_map(|row| row.target.clone()));
            self.navigation.request_reveal();
        }
        if self
            .hover
            .as_ref()
            .is_some_and(|target| !self.contains(target))
        {
            self.navigation.hover = None;
        }
        self.refresh_viewport();
    }
    fn cursor_anchor_visible(&self) -> bool {
        let Some(cursor) = &self.cursor else {
            return false;
        };
        let height = self.viewport_rows();
        let scroll = self.scroll.min(self.rows.len().saturating_sub(height));
        self.rows[scroll..].iter().take(height).any(|row| {
            (row.branch() || row.kind == Kind::Session) && row.target.as_ref() == Some(cursor)
        })
    }

    fn rebuild(&mut self) {
        let keep_visible = self.active && self.cursor_anchor_visible();
        self.navigation.rows.clear();
        self.pane_rows.clear();
        let multi = self.sessions.len() > 1 || self.session_roots;
        for session in &self.sessions {
            let owner = session.owner;
            if !self.navigation.rows.is_empty() {
                self.navigation.rows.push(TreeRow {
                    target: None,
                    owner,
                    parent: None,
                    kind: Kind::Native(SidebarRowKind::Spacer),
                    depth: 0,
                    last_sibling: true,
                    continuations: 0,
                    parent_row: None,
                });
            }
            let root = Target {
                owner,
                node: Node::Session,
            };
            if multi || session.group.status != SessionStatus::Online {
                self.navigation.rows.push(TreeRow {
                    target: Some(root.clone()),
                    owner,
                    parent: None,
                    kind: Kind::Session,
                    depth: 0,
                    last_sibling: true,
                    continuations: 0,
                    parent_row: None,
                });
                if self.collapsed.contains(&root) {
                    continue;
                }
            }
            if session.group.status != SessionStatus::Online {
                continue;
            }
            let mut hidden_below = None;
            for row in session.rows.iter() {
                let target = row.target.clone().map(|native| Target {
                    owner,
                    node: Node::Native(native),
                });
                let (parent, depth) = match row.kind {
                    SidebarRowKind::Workspace { .. } | SidebarRowKind::Spacer => {
                        (multi.then(|| root.clone()), u16::from(multi))
                    }
                    SidebarRowKind::Projects { index } => (
                        session
                            .registry
                            .workspaces
                            .get(index)
                            .map(|workspace| Target {
                                owner,
                                node: Node::Native(SidebarTarget::Workspace(workspace.id.clone())),
                            }),
                        1 + u16::from(multi),
                    ),
                    SidebarRowKind::Window { .. } => (
                        target.as_ref().and_then(|target| self.parent(target)),
                        1 + u16::from(multi),
                    ),
                    SidebarRowKind::ChatDetail { .. } => {
                        let grouped = target
                            .as_ref()
                            .and_then(|target| self.parent(target))
                            .is_some_and(|target| {
                                matches!(&target.node, Node::Native(SidebarTarget::Window { .. }))
                            });
                        (target.clone(), 2 + u16::from(grouped) + u16::from(multi))
                    }
                    SidebarRowKind::Graphical { .. } | SidebarRowKind::Chat { .. } => {
                        let parent = target.as_ref().and_then(|target| self.parent(target));
                        let grouped = parent.as_ref().is_some_and(|target| {
                            matches!(&target.node, Node::Native(SidebarTarget::Window { .. }))
                        });
                        (parent, 1 + u16::from(grouped) + u16::from(multi))
                    }
                    SidebarRowKind::Pane { index, .. } | SidebarRowKind::Detail { index } => {
                        let parent = target.as_ref().and_then(|target| self.parent(target));
                        let grouped = parent.as_ref().is_some_and(|target| {
                            matches!(&target.node, Node::Native(SidebarTarget::Window { .. }))
                        });
                        if matches!(row.kind, SidebarRowKind::Detail { .. }) {
                            let pane = session.registry.panes.get(index).and_then(|pane| {
                                pane.workspace_id.as_ref().map(|workspace| Target {
                                    owner,
                                    node: Node::Native(SidebarTarget::Pane {
                                        workspace: workspace.clone(),
                                        pane: pane.id.clone(),
                                    }),
                                })
                            });
                            (pane, 2 + u16::from(grouped) + u16::from(multi))
                        } else {
                            (parent, 1 + u16::from(grouped) + u16::from(multi))
                        }
                    }
                };
                if let Some(hidden) = hidden_below {
                    if depth > hidden {
                        continue;
                    }
                    hidden_below = None;
                }
                let collapsed = target
                    .as_ref()
                    .is_some_and(|target| self.collapsed.contains(target));
                let kind = match row.kind {
                    SidebarRowKind::Workspace { index, .. } => {
                        if collapsed {
                            hidden_below = Some(depth);
                        }
                        SidebarRowKind::Workspace { index, collapsed }
                    }
                    SidebarRowKind::Window {
                        workspace, index, ..
                    } => {
                        if collapsed {
                            hidden_below = Some(depth);
                        }
                        SidebarRowKind::Window {
                            workspace,
                            index,
                            collapsed,
                        }
                    }
                    other => other,
                };
                self.navigation.rows.push(TreeRow {
                    target,
                    owner,
                    parent,
                    kind: Kind::Native(kind),
                    depth,
                    last_sibling: true,
                    continuations: 0,
                    parent_row: None,
                });
            }
        }
        // Cache the visible hierarchy once; metadata rows do not end sibling groups.
        let mut seen = 0u8;
        for row in self.navigation.rows.iter_mut().rev() {
            if matches!(row.kind, Kind::Session) {
                seen = 0;
            } else if row.branch() {
                let bit = 1 << row.depth;
                row.last_sibling = seen & bit == 0;
                seen = (seen & (bit - 1)) | bit;
            }
        }
        let mut continuations = 0u8;
        let mut ancestors = [None; 4];
        for (index, row) in self.navigation.rows.iter_mut().enumerate() {
            let depth = usize::from(row.depth);
            if let (
                Kind::Native(
                    SidebarRowKind::Pane { .. }
                    | SidebarRowKind::Graphical { .. }
                    | SidebarRowKind::Chat { .. },
                ),
                Some(Target {
                    node: Node::Native(SidebarTarget::Pane { pane, .. }),
                    ..
                }),
            ) = (&row.kind, &row.target)
            {
                self.pane_rows
                    .entry(row.owner)
                    .or_default()
                    .insert(pane.clone(), index);
            }
            row.parent_row = depth
                .checked_sub(1)
                .and_then(|depth| ancestors.get(depth).copied().flatten());
            if row.branch() || matches!(row.kind, Kind::Session) {
                ancestors[depth] = Some(index);
                ancestors[depth + 1..].fill(None);
            }
            if matches!(row.kind, Kind::Session) {
                continuations = 0;
            } else if row.branch() {
                let bit = 1 << row.depth;
                continuations &= bit - 1;
                row.continuations = continuations;
                if !row.last_sibling {
                    continuations |= bit;
                }
                continue;
            }
            row.continuations = continuations;
        }
        // Only restore visibility lost to the rebuild, not to manual scrolling.
        if keep_visible && !self.cursor_anchor_visible() {
            self.navigation.request_reveal();
        }
    }
    pub(crate) fn menu_fold(&self, target: &Target) -> Option<bool> {
        if matches!(target.node, Node::Native(SidebarTarget::Pane { .. })) {
            return None;
        }
        if self.collapsed.contains(target) {
            Some(false)
        } else {
            self.rows
                .iter()
                .any(|row| row.parent.as_ref() == Some(target))
                .then_some(true)
        }
    }

    pub(crate) fn toggle_menu_fold(&mut self, target: Target) {
        if let Some(collapse) = self.menu_fold(&target) {
            if collapse {
                self.collapsed.insert(target.clone());
            } else {
                self.collapsed.remove(&target);
            }
            self.rebuild();
            self.repair(target.owner);
        }
    }

    pub fn fold(&mut self, collapsed: Option<bool>) {
        let Some(cursor) = self.cursor.clone() else {
            return;
        };
        let mut target = cursor.clone();
        match &cursor.node {
            Node::Native(SidebarTarget::Pane { .. }) => {
                if collapsed == Some(false) {
                    return;
                }
                let Some(parent) = self.parent(&cursor) else {
                    return;
                };
                target = parent;
            }
            Node::Native(SidebarTarget::Workspace(_)) if collapsed == Some(true) => {
                if let Some(parent) = self.parent(&cursor) {
                    self.select(parent);
                    self.refresh_viewport();
                    return;
                }
            }
            _ => {}
        }
        let fold = collapsed.unwrap_or(!self.collapsed.contains(&target));
        let changed = if fold {
            self.collapsed.insert(target.clone())
        } else {
            self.collapsed.remove(&target)
        };
        self.select(target.clone());
        if changed {
            self.rebuild();
        }
        self.repair(target.owner);
    }
    pub fn jump_session(&mut self, active: Owner) {
        if !self.session_roots {
            self.session_roots = true;
            if self.sessions.len() == 1 {
                self.rebuild();
                self.repair(active);
            }
        }
        let root = Target {
            owner: active,
            node: Node::Session,
        };
        let target = if self.contains(&root) {
            Some(root)
        } else {
            self.rows
                .iter()
                .find(|row| row.owner == active && row.target.is_some())
                .and_then(|row| row.target.clone())
        };
        if let Some(target) = target {
            self.select(target);
        }
        self.refresh_viewport();
    }

    /// Restore the default workspace-first projection after explicit root navigation.
    pub fn leave_session_roots(&mut self, active: Owner) {
        if std::mem::take(&mut self.session_roots) && self.sessions.len() == 1 {
            self.rebuild();
            self.repair(active);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::Sidebar;
    use bkpr_protocol::{LayoutNode, PaneInfo, PaneStatus, Window, Workspace};
    use std::time::{Duration, Instant};

    fn owner(slot: usize) -> Owner {
        Owner {
            slot,
            generation: 1,
        }
    }
    fn native(owner: Owner, node: SidebarTarget) -> Target {
        Target {
            owner,
            node: Node::Native(node),
        }
    }
    fn root(owner: Owner) -> Target {
        Target {
            owner,
            node: Node::Session,
        }
    }
    fn workspace(owner: Owner) -> Target {
        native(owner, SidebarTarget::Workspace("workspace".into()))
    }
    fn window(owner: Owner) -> Target {
        native(
            owner,
            SidebarTarget::Window {
                workspace: "workspace".into(),
                window: "one".into(),
            },
        )
    }
    fn pane(owner: Owner) -> Target {
        native(
            owner,
            SidebarTarget::Pane {
                workspace: "workspace".into(),
                pane: "first".into(),
            },
        )
    }
    fn session(owner: Owner, status: SessionStatus, grouped: bool) -> Arc<Session> {
        let pane = |id: &str, window: &str| PaneInfo {
            id: id.into(),
            workspace_id: Some("workspace".into()),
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
        };
        let window = |id: &str, pane: &str| Window {
            id: id.into(),
            name: id.into(),
            revision: 1,
            layout: Some(LayoutNode::Leaf {
                pane_id: pane.into(),
            }),
        };
        let mut windows = vec![window("one", "first")];
        let mut panes = vec![pane("first", "one")];
        if grouped {
            windows.push(window("two", "second"));
            panes.push(pane("second", "two"));
            panes.push(pane("first-sibling", "one"));
        }
        let registry = Arc::new(RegistrySnapshot {
            graphical_panes: Vec::new(),
            chat_panes: Vec::new(),
            revision: 1,
            workspaces: vec![Workspace {
                id: "workspace".into(),
                name: "workspace".into(),
                revision: 1,
                windows,
            }],
            panes,
        });
        let mut sidebar = Sidebar::default();
        sidebar.reconcile(&registry, Some("workspace"), Some("one"), Some("first"));
        Arc::new(Session {
            owner,
            can_stop: status == SessionStatus::Online,
            project_host: ProjectHost::Local,
            group: SessionGroup {
                name: format!("owner {}", owner.slot),
                host: None,
                status,
                detail: String::new(),
            },
            registry,
            rows: sidebar.rows.clone().into(),
            workspace: Some("workspace".into()),
            window: Some("one".into()),
            focused: Some("first".into()),
            snapshots: Arc::new(HashMap::new()),
            statuses: Arc::new(HashMap::new()),
            history: Arc::new(HashMap::new()),
        })
    }

    #[test]
    fn project_slots_survive_reconnect_without_cross_session_or_host_collisions() {
        let mut first = session(owner(0), SessionStatus::Online, true);
        let mut remote = session(owner(1), SessionStatus::Online, false);
        let project = crate::ci::tests::project();
        let first_mut = Arc::get_mut(&mut first).unwrap();
        let registry = Arc::make_mut(&mut first_mut.registry);
        registry.panes[0].project = Some(project.clone());
        let mut worktree = project.clone();
        worktree.repository.as_mut().unwrap().root = "/linked".into();
        worktree.repository.as_mut().unwrap().git_dir = "/repo/.git/worktrees/linked".into();
        registry.panes[1].project = Some(worktree.clone());
        let remote_mut = Arc::get_mut(&mut remote).unwrap();
        remote_mut.project_host = ProjectHost::Remote {
            destination: "builder".into(),
            ssh_config: None,
        };
        Arc::make_mut(&mut remote_mut.registry).panes[0].project = Some(project.clone());
        let mut tree = Tree::new();
        tree.reconcile(vec![first.clone(), remote.clone()], owner(0));
        assert_eq!(tree.project_slots(owner(0)).slot(&project), Some(0));
        assert_eq!(tree.project_slots(owner(0)).slot(&worktree), Some(0));
        assert_eq!(tree.project_slots(owner(1)).slot(&project), Some(1));
        // A second local backend sees the same canonical common directory.
        let mut second = session(owner(2), SessionStatus::Online, false);
        Arc::make_mut(&mut Arc::get_mut(&mut second).unwrap().registry).panes[0].project =
            Some(project.clone());
        tree.reconcile(
            vec![first.clone(), remote.clone(), second.clone()],
            owner(0),
        );
        assert_eq!(tree.project_slots(owner(2)).slot(&project), Some(0));
        tree.reconcile(vec![first.clone(), second.clone()], owner(0));
        let mut reconnect = remote.as_ref().clone();
        reconnect.owner.generation += 1;
        let reconnected = reconnect.owner;
        tree.reconcile(vec![first, Arc::new(reconnect), second], owner(0));
        assert_eq!(tree.project_slots(reconnected).slot(&project), Some(1));
        assert_eq!(tree.project_slots(owner(1)).slot(&project), None);
        assert_eq!(tree.project_capacity(), 2);
    }

    #[test]
    fn every_online_owner_has_its_own_subtree_even_with_identical_native_ids() {
        let mut tree = Tree::new();
        tree.reconcile(
            vec![
                session(owner(0), SessionStatus::Online, true),
                session(owner(1), SessionStatus::Online, false),
                session(owner(2), SessionStatus::Connecting, true),
                session(owner(3), SessionStatus::Offline, true),
            ],
            owner(0),
        );
        for slot in 0..4 {
            assert!(tree.contains(&root(owner(slot))));
        }
        assert!(tree.contains(&pane(owner(0))));
        assert!(tree.contains(&pane(owner(1))));
        assert!(!tree.contains(&pane(owner(2))));
        assert!(!tree.contains(&pane(owner(3))));
        let first = tree
            .rows
            .iter()
            .find(|row| row.target.as_ref() == Some(&pane(owner(0))))
            .unwrap();
        let second = tree
            .rows
            .iter()
            .find(|row| row.target.as_ref() == Some(&pane(owner(1))))
            .unwrap();
        assert_eq!(first.parent, Some(window(owner(0))));
        assert_eq!(first.depth, 3);
        assert_eq!(second.parent, Some(workspace(owner(1))));
        assert_eq!(second.depth, 2);
        assert_ne!(first.target, second.target);
        let singleton = native(
            owner(0),
            SidebarTarget::Pane {
                workspace: "workspace".into(),
                pane: "second".into(),
            },
        );
        let row = tree
            .rows
            .iter()
            .find(|row| row.target.as_ref() == Some(&singleton))
            .unwrap();
        assert_eq!(row.parent, Some(workspace(owner(0))));
        assert_eq!(row.depth, 2);
    }

    #[test]
    fn single_owner_preserves_native_rows_and_folding_without_a_session_parent() {
        let session = session(owner(0), SessionStatus::Online, false);
        let mut tree = Tree::new();
        tree.reconcile(vec![session.clone()], owner(0));
        assert_eq!(tree.rows.len(), session.rows.len());
        for (row, native) in tree.rows.iter().zip(session.rows.iter()) {
            assert_eq!(row.kind, Kind::Native(native.kind));
            assert_eq!(
                row.target,
                native.target.clone().map(|node| Target {
                    owner: owner(0),
                    node: Node::Native(node),
                })
            );
        }
        assert_eq!(tree.rows[0].parent, None);
        assert_eq!(tree.rows[0].depth, 0);
        tree.enter();
        tree.fold(Some(true));
        assert_eq!(tree.cursor, Some(workspace(owner(0))));
        assert_eq!(tree.rows.len(), 1);
        tree.fold(Some(false));
        assert!(tree.contains(&pane(owner(0))));
        tree.select(workspace(owner(0)));
        tree.fold(Some(true));
        assert_eq!(tree.cursor, Some(workspace(owner(0))));
        assert_eq!(tree.rows.len(), 1);
    }

    #[test]
    fn explicit_session_navigation_exposes_the_sole_root_until_leaving() {
        let mut tree = Tree::new();
        tree.reconcile(
            vec![session(owner(0), SessionStatus::Connecting, false)],
            owner(0),
        );
        assert_eq!(tree.rows.len(), 1);
        assert_eq!(tree.rows[0].kind, Kind::Session);
        assert_eq!(tree.cursor, Some(root(owner(0))));
        tree.enter();
        tree.jump_session(owner(0));
        assert_eq!(tree.cursor, Some(root(owner(0))));
        tree.reconcile(
            vec![session(owner(0), SessionStatus::Online, false)],
            owner(0),
        );
        assert!(tree.contains(&root(owner(0))));
        assert_eq!(tree.cursor, Some(root(owner(0))));
        tree.jump_session(owner(0));
        assert_eq!(tree.cursor, Some(root(owner(0))));
        tree.active = false;
        tree.leave_session_roots(owner(0));
        assert!(!tree.contains(&root(owner(0))));
        assert_eq!(tree.cursor, Some(pane(owner(0))));
        tree.reconcile(
            vec![session(owner(0), SessionStatus::Offline, false)],
            owner(0),
        );
        assert_eq!(tree.rows.len(), 1);
        assert_eq!(tree.cursor, Some(root(owner(0))));
    }

    #[test]
    fn native_folds_and_direct_workspace_parent_use_the_same_tree() {
        let mut tree = Tree::new();
        tree.reconcile(
            vec![
                session(owner(0), SessionStatus::Online, true),
                session(owner(1), SessionStatus::Online, false),
            ],
            owner(0),
        );
        tree.enter();
        tree.fold(Some(true));
        assert_eq!(tree.cursor, Some(window(owner(0))));
        assert!(!tree.contains(&pane(owner(0))));
        assert!(tree.contains(&pane(owner(1))));
        tree.fold(Some(false));
        assert!(tree.contains(&pane(owner(0))));
        tree.select(workspace(owner(0)));
        tree.fold(Some(true));
        assert_eq!(tree.cursor, Some(root(owner(0))));
        assert!(tree.contains(&pane(owner(0))));
        tree.fold(Some(true));
        assert!(!tree.contains(&workspace(owner(0))));
        assert!(tree.contains(&pane(owner(1))));
        tree.fold(Some(false));
        assert!(tree.contains(&pane(owner(0))));
        tree.jump_session(owner(1));
        assert_eq!(tree.cursor, Some(root(owner(1))));
    }

    fn with_model(source: &Session, pane: &str) -> Arc<Session> {
        use bkpr_protocol::{
            HarnessInfo, HarnessKind, HarnessModel, HarnessModelKind, ManagedHarness,
        };
        let mut session = source.clone();
        let registry = Arc::make_mut(&mut session.registry);
        registry.revision += 1;
        let pane = registry
            .panes
            .iter_mut()
            .find(|entry| entry.id == pane)
            .unwrap();
        pane.harness = Some(HarnessInfo {
            kind: HarnessKind::Claude,
            pid: 41,
            birth: "fixture".into(),
            cwd: "/fixture".into(),
            managed: Some(ManagedHarness {
                launch_id: "fixture".into(),
                conversation: None,
                error: None,
                first_prompt_submitted_at_ms: None,
                model: Some(Arc::new(HarnessModel {
                    kind: HarnessModelKind::Selected,
                    id: "fixture-model".into(),
                    provider: None,
                    label: None,
                })),
            }),
            launch_selector: None,
            durable_integration: None,
            integration_resolved: true,
        });
        let mut sidebar = Sidebar::default();
        sidebar.reconcile(registry, Some("workspace"), Some("one"), Some("first"));
        session.rows = std::mem::take(&mut sidebar.rows).into();
        Arc::new(session)
    }

    #[test]
    fn first_model_row_keeps_keyboard_selection_visible_on_arrival_and_removal() {
        let owner = owner(0);
        let source = session(owner, SessionStatus::Online, true);
        let modeled = with_model(&source, "first");
        let target = native(
            owner,
            SidebarTarget::Pane {
                workspace: "workspace".into(),
                pane: "first-sibling".into(),
            },
        );
        let mut tree = Tree::new();
        tree.reconcile(vec![source.clone()], owner);
        tree.enter();
        tree.select(target.clone());
        tree.viewport(2);
        let initial_scroll = tree.scroll;
        assert_eq!(tree.rows[initial_scroll + 1].target.as_ref(), Some(&target));

        tree.reconcile(vec![modeled.clone()], owner);
        assert_eq!(tree.cursor.as_ref(), Some(&target));
        assert_eq!(tree.scroll, initial_scroll + 1);
        assert_eq!(tree.rows[tree.scroll + 1].target.as_ref(), Some(&target));

        tree.viewport(1);
        assert_eq!(tree.rows[tree.scroll].target.as_ref(), Some(&target));
        tree.reconcile(vec![source.clone()], owner);
        assert_eq!(tree.rows[tree.scroll].target.as_ref(), Some(&target));

        tree.scroll_by(isize::MIN);
        assert_ne!(tree.rows[tree.scroll].target.as_ref(), Some(&target));
        let manual_scroll = tree.scroll;
        tree.reconcile(vec![modeled], owner);
        assert_eq!(tree.cursor.as_ref(), Some(&target));
        assert_eq!(tree.scroll, manual_scroll);
        assert_ne!(tree.rows[tree.scroll].target.as_ref(), Some(&target));
    }

    #[test]
    fn model_removal_keeps_the_selected_pane_title_above_its_detail_row() {
        let owner = owner(0);
        let source = session(owner, SessionStatus::Online, true);
        let selected_model = with_model(&source, "first-sibling");
        let both_models = with_model(&selected_model, "first");
        let target = native(
            owner,
            SidebarTarget::Pane {
                workspace: "workspace".into(),
                pane: "first-sibling".into(),
            },
        );
        let mut tree = Tree::new();
        tree.reconcile(vec![both_models.clone()], owner);
        tree.enter();
        tree.select(target.clone());
        tree.viewport(1);
        let visible = |tree: &Tree| {
            let row = &tree.rows[tree.scroll];
            (row.target.clone(), row.kind)
        };
        let title = visible(&tree);
        assert!(matches!(title.1, Kind::Native(SidebarRowKind::Pane { .. })));
        assert_eq!(title.0.as_ref(), Some(&target));

        tree.reconcile(vec![selected_model.clone()], owner);
        assert_eq!(visible(&tree), title);

        tree.reconcile(vec![both_models], owner);
        tree.scroll_by(1);
        let detail = visible(&tree);
        assert!(matches!(
            detail.1,
            Kind::Native(SidebarRowKind::Detail { .. })
        ));
        assert_eq!(detail.0.as_ref(), Some(&target));
        let manual_scroll = tree.scroll;

        tree.reconcile(vec![selected_model], owner);
        assert_eq!(tree.cursor.as_ref(), Some(&target));
        assert_eq!(tree.scroll, manual_scroll);
        assert_ne!(visible(&tree), title);
    }

    #[test]
    fn unchanged_and_reordered_owners_preserve_selection_and_scroll() {
        let first = session(owner(0), SessionStatus::Online, true);
        let second = session(owner(1), SessionStatus::Online, true);
        let mut tree = Tree::new();
        tree.reconcile(vec![first.clone(), second.clone()], owner(0));
        tree.enter();
        tree.select(pane(owner(1)));
        tree.hover(Some(&window(owner(0))));
        tree.viewport(2);
        tree.scroll_by(isize::MAX);
        let scroll = tree.scroll;
        tree.reconcile(vec![first.clone(), second.clone()], owner(0));
        assert_eq!(tree.scroll, scroll);
        assert_eq!(tree.cursor, Some(pane(owner(1))));
        assert_eq!(tree.hover, Some(window(owner(0))));
        tree.reconcile(vec![second, first], owner(0));
        assert_eq!(tree.rows[0].owner, owner(1));
        assert_eq!(tree.cursor, Some(pane(owner(1))));
        assert_eq!(tree.hover, Some(window(owner(0))));
        tree.navigate(isize::MIN);
        assert_eq!(tree.cursor, Some(root(owner(1))));
        assert_eq!(tree.scroll, 0);
        assert_eq!(tree.hover, None);
    }

    #[test]
    fn disconnect_removal_and_generation_replacement_cannot_alias_other_owners() {
        let mut tree = Tree::new();
        tree.reconcile(
            vec![
                session(owner(0), SessionStatus::Online, false),
                session(owner(1), SessionStatus::Online, false),
            ],
            owner(0),
        );
        tree.enter();
        tree.select(pane(owner(1)));
        tree.hover(Some(&pane(owner(1))));
        tree.reconcile(
            vec![
                session(owner(0), SessionStatus::Online, false),
                session(owner(1), SessionStatus::Offline, false),
            ],
            owner(0),
        );
        assert_eq!(tree.cursor, Some(root(owner(1))));
        assert_eq!(tree.hover, None);
        tree.fold(Some(true));
        tree.hover(Some(&root(owner(1))));
        let replacement = Owner {
            slot: 1,
            generation: 2,
        };
        tree.reconcile(
            vec![
                session(owner(0), SessionStatus::Online, false),
                session(replacement, SessionStatus::Online, false),
            ],
            owner(0),
        );
        assert!(!tree.contains(&root(owner(1))));
        assert!(tree.contains(&pane(replacement)));
        assert_eq!(tree.cursor, Some(root(replacement)));
        assert_eq!(tree.hover, None);
        tree.reconcile(Vec::new(), owner(0));
        tree.navigate(1);
        assert_eq!(tree.cursor, None);
        assert_eq!(tree.scroll, 0);
    }

    #[test]
    fn reconnect_keeps_foreign_session_focus_and_sole_online_uses_fresh_native_focus() {
        let mut tree = Tree::new();
        tree.reconcile(
            vec![
                session(owner(0), SessionStatus::Online, false),
                session(owner(1), SessionStatus::Online, true),
            ],
            owner(0),
        );
        tree.enter();
        tree.select(native(
            owner(1),
            SidebarTarget::Pane {
                workspace: "workspace".into(),
                pane: "second".into(),
            },
        ));
        let replacement = Owner {
            slot: 1,
            generation: 2,
        };
        tree.reconcile(
            vec![
                session(owner(0), SessionStatus::Online, false),
                session(replacement, SessionStatus::Connecting, true),
            ],
            owner(0),
        );
        assert_eq!(tree.cursor, Some(root(replacement)));
        let online = Owner {
            slot: 1,
            generation: 3,
        };
        tree.reconcile(vec![session(online, SessionStatus::Online, true)], owner(0));
        assert!(!tree.contains(&root(online)));
        assert_eq!(tree.cursor, Some(pane(online)));
        assert_ne!(
            tree.cursor,
            Some(native(
                online,
                SidebarTarget::Pane {
                    workspace: "workspace".into(),
                    pane: "second".into(),
                }
            ))
        );
    }

    #[test]
    fn modal_focus_from_retired_generation_does_not_replace_repaired_selection() {
        let mut tree = Tree::new();
        tree.reconcile(
            vec![
                session(owner(0), SessionStatus::Online, false),
                session(owner(1), SessionStatus::Online, true),
            ],
            owner(0),
        );
        tree.enter();
        tree.select(pane(owner(1)));
        let replacement = Owner {
            slot: 1,
            generation: 2,
        };
        tree.reconcile(
            vec![
                session(owner(0), SessionStatus::Online, false),
                session(replacement, SessionStatus::Connecting, true),
            ],
            owner(0),
        );
        assert_eq!(tree.cursor, Some(root(replacement)));
        tree.restore_focus(pane(owner(1)));
        assert_eq!(tree.cursor, Some(root(replacement)));
        tree.restore_focus(root(owner(0)));
        assert_eq!(tree.cursor, Some(root(owner(0))));
    }

    #[test]
    fn detail_rows_share_one_navigation_stop_and_clicks_are_owner_qualified() {
        let mut first = session(owner(0), SessionStatus::Online, false);
        let metadata = Arc::get_mut(&mut first).unwrap();
        let mut rows = metadata.rows.to_vec();
        rows.push(SidebarRow {
            target: Some(SidebarTarget::Pane {
                workspace: "workspace".into(),
                pane: "first".into(),
            }),
            kind: SidebarRowKind::Detail { index: 0 },
        });
        metadata.rows = rows.into();
        let mut tree = Tree::new();
        tree.reconcile(
            vec![first, session(owner(1), SessionStatus::Online, false)],
            owner(0),
        );
        tree.enter();
        tree.navigate(1);
        assert_eq!(tree.cursor, Some(root(owner(1))));
        let detail = tree
            .rows
            .iter()
            .find(|row| matches!(row.kind, Kind::Native(SidebarRowKind::Detail { .. })))
            .unwrap();
        assert_eq!(detail.parent, Some(pane(owner(0))));
        assert_eq!(detail.depth, 3);
        let now = Instant::now();
        assert!(!tree.click(pane(owner(0)), now));
        assert!(!tree.click(pane(owner(1)), now + Duration::from_millis(100)));
        assert!(tree.click(pane(owner(1)), now + Duration::from_millis(200)));
    }
}
